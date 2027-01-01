//! The entry point for a fuzzer that is guided by coverage, see `fuzz/README.md`. Its peers have
//! passed the handshake and send whatever the input says. Not part of the crate otherwise.
use super::*;
use crate::handle::{Command, Handle};
use crate::hub::{Action, Hub};
use crate::{Hear, Limits, PipeOffer, PipeReader, PipeWriter, StreamKind, part::Role};
use std::{
    collections::VecDeque,
    pin::pin,
    sync::OnceLock,
    task::{Context, Poll, Waker},
    time::Duration,
};
use tokio::sync::mpsc;
use velark_native::{CloseReason, Config, ConnId, Endpoint, Identity};

const NAMES: [&str; 2] = ["a", "b"];
const KINDS: [StreamKind; 3] = [StreamKind::Voice, StreamKind::Video, StreamKind::Data];

/// Two sessions. Only the engine can make their names, which takes far longer than the rest.
fn sessions(now: Instant) -> [ConnId; 2] {
    static MADE: OnceLock<[ConnId; 2]> = OnceLock::new();
    *MADE.get_or_init(|| {
        let config = Config::new(Identity::from_private([1; 32]), vec![]);
        let mut engine = Endpoint::new(now, config).expect("a valid configuration");
        [2, 3].map(|n| {
            let key = Identity::from_private([n; 32]).public();
            let to = ([192, 0, 2, n], 5).into();
            engine.connect(now, to, key).expect("room for a session")
        })
    })
}

/// What a future gives without waiting for anything.
fn at_once<T>(f: impl Future<Output = T>) -> Option<T> {
    match pin!(f).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => Some(value),
        Poll::Pending => None,
    }
}

/// The ends of pipes that the application holds.
#[derive(Default)]
struct Held {
    writers: VecDeque<PipeWriter>,
    offers: VecDeque<PipeOffer>,
    readers: VecDeque<PipeReader>,
}

struct Side {
    hub: Hub,
    handle: Handle,
    /// What the ends of pipes ask of the node. All of it is to look at a pipe.
    commands: mpsc::Receiver<Command>,
    pipes: Held,
    /// The newest sessions, as the application knows them.
    who: VecDeque<PeerId>,
    role: Role,
    now: Instant,
    peers: Vec<ConnId>,
    hello: Vec<u8>,
    /// Joins that the application of a server has yet to answer.
    asked: VecDeque<Arc<Ask>>,
    /// Joins of a client, which are over when nobody holds these.
    answers: VecDeque<Answer>,
    /// The next room that a client gets into.
    next: u16,
}
impl Side {
    /// Begin a session and get into a room. No input would do that often.
    fn meet(&mut self, i: usize) {
        let (now, conn) = (self.now, self.peers[i]);
        self.hub.connected(now, conn, [i as u8; 32]);
        self.hub.message(now, conn, 0, &self.hello);
        self.hub.message(now, conn, 0, &[crate::hello::WELCOME]);
        if self.role == Role::Server {
            self.hub
                .message(now, conn, 0, &[JOIN, 0, 0, 0, 0, 1, b'a', 0, 0]);
            self.collect();
            if let Some(ask) = self.asked.pop_back() {
                self.accept(&ask);
            }
            return;
        }
        // After an accident it asks for its old rooms by itself.
        if self.answers.is_empty() {
            self.join("a");
        }
        while let Some(action) = self.hub.action() {
            let Action::Send(_, _, message) = action else {
                continue;
            };
            if let [JOIN, a, b, c, d, ..] = message[..] {
                let [high, low] = self.next.to_be_bytes();
                self.next = self.next % 3 + 1;
                // We are member 1, and there is member 2.
                let answer = [
                    ACCEPTED, a, b, c, d, high, low, 0, 0, 0, 1, 0, 1, 0, 0, 0, 2,
                ];
                self.hub.message(now, conn, 0, &answer);
            }
        }
    }
    fn join(&mut self, name: &str) {
        let join = |p: &mut Parts, _, out: &mut Out| p.rooms.join(name.into(), b"", out);
        self.answers.extend(self.hub.with(self.now, join));
        // As an application that gives up on the oldest.
        if self.answers.len() > 4 {
            self.answers.pop_front();
        }
    }
    fn accept(&mut self, ask: &Ask) {
        self.hub.with(self.now, |p, _, out| {
            let _ = p.rooms.accept(ask.peer, ask.serial, out);
        });
    }
    /// Take what the application hears.
    fn collect(&mut self) {
        for (_, event) in self.hub.take_caused() {
            match event {
                Event::JoinRequest(JoinRequest(ask)) => self.asked.push_back(ask),
                Event::Connected { peer, .. } => self.who.push_front(peer),
                Event::Pipe(mut offer) => {
                    offer.attach(&self.handle);
                    self.pipes.offers.push_back(offer);
                }
                _ => {}
            }
        }
        self.asked.truncate(16);
        self.who.truncate(2);
        // The others are refused by that.
        self.pipes.offers.truncate(8);
    }
    /// Do what the driver does after each step. Who broke the rules comes back.
    fn settle(&mut self) {
        let mut ended = vec![];
        while let Some(action) = self.hub.action() {
            if let Action::Close(conn, _) = action {
                ended.push(conn);
            }
        }
        self.collect();
        for conn in ended {
            if let Some(i) = self.peers.iter().position(|&p| p == conn) {
                self.again(i);
            }
        }
    }
    /// Do something with a pipe, the one that had to wait longest.
    fn pipe(&mut self, what: usize, much: usize) {
        let held = &mut self.pipes;
        match what {
            0 => {
                let to = self.who.get(much % 2).copied();
                let handle = self.handle.clone();
                let open = |p: &mut Parts, _, _: &mut Out| p.pipes.open(to, vec![1; much], handle);
                held.writers.extend(self.hub.with(self.now, open));
                if held.writers.len() > 6 {
                    held.writers.pop_front();
                }
            }
            1 => {
                if let Some(mut writer) = held.writers.pop_front() {
                    let _ = writer.try_write(&vec![7; 1 << (6 * much)]);
                    held.writers.push_back(writer);
                }
            }
            2 => {
                if let Some(writer) = held.writers.pop_front() {
                    at_once(writer.finish());
                }
            }
            3 => drop(held.writers.pop_front()),
            4 => {
                let offer = held.offers.pop_front();
                held.readers.extend(offer.and_then(PipeOffer::accept));
            }
            5 => {
                if let Some(offer) = held.offers.pop_front() {
                    offer.refuse(much as u16);
                }
            }
            6 => {
                if let Some(mut reader) = held.readers.pop_front() {
                    if let Some(Ok(Some(bytes))) = at_once(reader.read()) {
                        assert!(!bytes.is_empty());
                    }
                    held.readers.push_back(reader);
                }
            }
            _ => match (held.readers.pop_front(), much) {
                (Some(reader), 1) => reader.stop(9),
                (Some(reader), 2) => drop(at_once(reader.read_to_end(1000))),
                (reader, _) => drop(reader),
            },
        }
        let mut asked = false;
        while self.commands.try_recv().is_ok() {
            asked = true;
        }
        // The same at the time of the input, which the real clock knows nothing of.
        if asked || what == 0 {
            let who = self.who.clone();
            self.hub.with(self.now, |p, _, _| {
                who.iter().for_each(|&peer| p.pipes.touch(peer));
            });
            self.hub.tick(self.now);
        }
    }
    fn again(&mut self, i: usize) {
        self.hub.closed(self.now, self.peers[i], CloseReason::Idle);
        self.meet(i);
    }
}

/// Messages of two clients to a server, or of a server to a client, between things that the
/// application does. All begin in one room.
///
/// The first byte of the input says who we are. The rest is a list of steps, and each begins with
/// a byte that says what to do.
pub fn messages(data: &[u8]) {
    let Some((&role, mut data)) = data.split_first() else {
        return;
    };
    let (role, count) = match role % 2 {
        0 => (Role::Server, 2),
        _ => (Role::Client, 1),
    };
    let (now, limits) = (Instant::now(), Limits::default());
    let (handle, commands) = Handle::new();
    let mut side = Side {
        hub: Hub::new(role, &limits),
        handle,
        commands,
        pipes: Held::default(),
        who: VecDeque::new(),
        role,
        now,
        peers: sessions(now)[..count].to_vec(),
        hello: crate::hello::Hello::new(&limits).write(),
        asked: VecDeque::new(),
        answers: VecDeque::new(),
        next: 1,
    };
    (0..count).for_each(|i| side.meet(i));
    side.settle();
    // Or this would search next to nothing, without a word.
    side.hub.with(now, |p, _, _| match role {
        Role::Server => assert_eq!(p.rooms.server.rooms[&RoomId(1)].members.len(), 2),
        Role::Client => assert!(p.rooms.client.rooms.contains_key(&RoomId(1))),
    });
    assert_eq!(side.who.len(), count);
    let mut streams: VecDeque<(u64, Arc<AtomicBool>)> = VecDeque::new();
    while let Some((&step, rest)) = data.split_first() {
        data = rest;
        let more = usize::from(step >> 3);
        let room = RoomId(more as u16 % 4);
        let key = more as u32 % 5;
        let now = side.now;
        match step & 7 {
            0..=2 => {
                let Some((len, rest)) = data.split_first_chunk() else {
                    return;
                };
                let len = u16::from_be_bytes(*len);
                let peer = side.peers[usize::from(len >> 15) % count];
                let len = usize::from(len & 0x7fff).min(rest.len());
                let (message, rest) = rest.split_at(len);
                data = rest;
                // Mostly the channel that the message belongs to.
                let kind = message.first().copied().unwrap_or(0);
                let right = (0..10).find(|&c| crate::wire::Area::of(kind, c).is_some());
                let channel = match (more, right) {
                    (10.., Some(right)) => right,
                    _ => more as u8 % 10,
                };
                side.hub.message(now, peer, channel, message);
            }
            3 => {
                let started = side.hub.with(now, |p, now, out| {
                    let to = (more >= 16).then_some(MemberId(key));
                    p.streams.start(now, room, to, KINDS[more % 3], out)
                });
                streams.extend(started.map(|(slot, _, over, _)| (slot, over)));
                if streams.len() > 4 {
                    streams.pop_front();
                }
            }
            4 => {
                side.now += Duration::from_millis((more * more * more) as u64);
                side.hub.tick(side.now);
            }
            5 if role == Role::Client => match more % 4 {
                0 | 1 => side.join(NAMES[more % 2]),
                2 => side
                    .hub
                    .with(now, |p, _, out| _ = p.rooms.send(room, &[step; 100], out)),
                _ => side
                    .hub
                    .with(now, |p, _, out| _ = p.rooms.leave(room, None, out)),
            },
            5 => side.hub.with(now, |p, _, out| match more % 8 {
                0 => drop(p.rooms.send(room, &[step; 100], out)),
                1 | 2 => drop(p.state.set(room, key, &vec![step; more * 100])),
                3 => drop(p.state.remove(room, key)),
                4 => drop(p.rooms.kick(room, MemberId(key), 1, out)),
                5 => drop(p.state.set_for(room, key, &[step; 50], &[MemberId(1)])),
                n => drop(
                    p.streams
                        .hear(room, KINDS[more % 3], [Hear::Too, Hear::Alone][n % 2]),
                ),
            }),
            6 if more % 4 == 0 => {
                if let Some(ask) = side.asked.pop_front() {
                    side.accept(&ask);
                }
            }
            6 if more % 4 == 1 => {
                let within = now + Duration::from_secs(1);
                side.hub.with(now, |p, now, out| {
                    let to = Some(PeerId(1 + more as u64 / 16));
                    drop(p.calls.start(now, to, 1, &[step; 20], within, out));
                });
            }
            6 => {
                for (slot, over) in &streams {
                    let meta = (more as u32, more as u64 * 1000, None);
                    side.hub.with(now, |p, now, out| {
                        p.streams.push(now, *slot, over, meta, &[step; 60], out)
                    });
                }
            }
            7 if more >= 8 => side.pipe(more % 8, more / 8),
            // One goes and comes again.
            _ => side.again(more % count),
        }
        side.settle();
        side.hub.with(side.now, |p, _, _| p.pipes.check());
    }
}

#[cfg(test)]
mod tests {
    /// Keeps the entry point alive between runs of the fuzzer, and searches a little.
    #[test]
    fn random_messages_do_no_harm() {
        let mut dice = 5_u64;
        let mut roll = || {
            dice ^= dice << 13;
            dice ^= dice >> 7;
            dice ^= dice << 17;
            (dice >> 16) as usize
        };
        for _ in 0..3000 {
            let mut data = vec![roll() as u8];
            for _ in 0..roll() % 40 {
                let len = roll() % 30;
                // Something with a pipe, which chance alone hardly ever follows up.
                if roll() % 2 == 0 {
                    data.push(((8 + roll() % 24) << 3 | 7) as u8);
                }
                data.push(roll() as u8);
                data.extend([(roll() % 2 * 128) as u8, len as u8]);
                // Kinds of messages are small numbers, and so is most of what they hold.
                data.push((roll() % 0x58) as u8);
                data.extend((1..len.max(1)).map(|_| (roll() % 8) as u8));
            }
            super::messages(&data);
        }
    }
}
