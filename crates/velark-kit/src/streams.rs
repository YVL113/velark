//! Voice in a room. The server sees the encoded audio and chooses who can hear it.
//! A client sends one encoded unit at a time. The server relays only explicitly
//! routed streams. The receiving client reorders them using the capture clock.
//! A missing frame never holds up its successor. Decoding and concealment belong
//! to the application.
use crate::{
    Event, MemberId, PeerId, Room, RoomId,
    hello::Limits,
    part::{Membership, Out, Part, Role, Violation},
    wire::{Channel, Reader},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

const UP: u8 = 0x40;
const DOWN: u8 = 0x41;
const STREAMS: usize = 8;
const BUFFER: usize = 32;
const DELAY: Duration = Duration::from_millis(60);
const GRACE: Duration = Duration::from_millis(10);
const MAX_WAIT: Duration = Duration::from_millis(140);
const IDLE: Duration = Duration::from_secs(2);
/// The downlink adds a kind, room, recipient, speaker, stream, number and capture time.
pub const MAX_VOICE_BYTES: usize = 2048 - (1 + 2 + 4 + 4 + 2 + 4 + 8);

/// A single encoded unit. All times except `captured_us` are local to the receiver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceFrame {
    pub room: RoomId,
    pub from: MemberId,
    pub stream: u16,
    pub number: u32,
    /// Microseconds on the speaker's monotonic clock.
    pub captured_us: u64,
    pub body: Vec<u8>,
    /// Discard the unit if a slow consumer misses this deadline.
    pub expires: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum VoiceError {
    Closed,
    WrongRole,
    NotMember,
    InvalidFrame,
    StreamLimit,
    /// Start a new stream when the number space runs out.
    Exhausted,
}
impl std::fmt::Display for VoiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "voice: {self:?}")
    }
}
impl std::error::Error for VoiceError {}

impl Room {
    /// Send one encoded frame from a client. Use strictly increasing capture times
    /// per stream. Up to eight streams can be used per session. Delivery is best effort.
    pub async fn send_voice(
        &self,
        stream: u16,
        captured_us: u64,
        body: &[u8],
    ) -> Result<(), VoiceError> {
        if !(1..=MAX_VOICE_BYTES).contains(&body.len()) {
            return Err(VoiceError::InvalidFrame);
        }
        let room = self.id;
        let member = self.member.ok_or(VoiceError::WrongRole)?;
        let data = body.to_vec();
        self.handle
            .with(move |p, _, out| {
                if !p.rooms.active(room, member) {
                    return Err(VoiceError::NotMember);
                }
                p.streams.send(room, stream, captured_us, &data, out)
            })
            .await
            .map_err(|_| VoiceError::Closed)?
    }

    /// Server only. Replace the audience for a speaker's stream. Empty revokes it.
    /// All members must be in this room. The server can read all relayed audio.
    pub async fn route_voice(
        &self,
        speaker: MemberId,
        stream: u16,
        audience: &[MemberId],
    ) -> Result<(), VoiceError> {
        if audience.len() > 256 {
            return Err(VoiceError::StreamLimit);
        }
        let key = (self.id, speaker, stream);
        let audience = audience.iter().copied().collect();
        self.handle
            .with(move |p, _, _| p.streams.route(key, audience))
            .await
            .map_err(|_| VoiceError::Closed)?
    }
}

type Key = (RoomId, MemberId, u16);

pub(crate) struct Streams {
    role: Role,
    members: BTreeMap<(RoomId, MemberId), PeerId>,
    routes: BTreeMap<Key, BTreeSet<MemberId>>,
    sending: BTreeMap<(RoomId, u16), (u32, u64)>,
    playing: BTreeMap<Key, Playout>,
}
impl Streams {
    pub fn new(role: Role, _limits: &Limits) -> Self {
        Self {
            role,
            members: BTreeMap::new(),
            routes: BTreeMap::new(),
            sending: BTreeMap::new(),
            playing: BTreeMap::new(),
        }
    }

    fn route(&mut self, key: Key, audience: BTreeSet<MemberId>) -> Result<(), VoiceError> {
        if self.role != Role::Server {
            return Err(VoiceError::WrongRole);
        }
        let (room, speaker, _) = key;
        let source = self
            .members
            .get(&(room, speaker))
            .ok_or(VoiceError::NotMember)?;
        if audience.is_empty() {
            self.routes.remove(&key);
            return Ok(());
        }
        if audience
            .iter()
            .any(|m| !self.members.contains_key(&(room, *m)))
        {
            return Err(VoiceError::NotMember);
        }
        if !self.routes.contains_key(&key)
            && self
                .routes
                .keys()
                .filter(|(room, member, _)| self.members.get(&(*room, *member)) == Some(source))
                .count()
                >= STREAMS
        {
            return Err(VoiceError::StreamLimit);
        }
        self.routes.insert(key, audience);
        Ok(())
    }

    fn send(
        &mut self,
        room: RoomId,
        stream: u16,
        captured: u64,
        body: &[u8],
        out: &mut Out,
    ) -> Result<(), VoiceError> {
        if self.role != Role::Client {
            return Err(VoiceError::WrongRole);
        }
        let (&(_, member), &peer) = self
            .members
            .iter()
            .find(|((r, _), _)| *r == room)
            .ok_or(VoiceError::NotMember)?;
        let key = (room, stream);
        let seq = match self.sending.get(&key) {
            Some(&(_, last)) if captured <= last => return Err(VoiceError::InvalidFrame),
            Some(&(n, _)) => n.checked_add(1).ok_or(VoiceError::Exhausted)?,
            None if self.sending.len() >= STREAMS => return Err(VoiceError::StreamLimit),
            None => 0,
        };
        self.sending.insert(key, (seq, captured));
        let mut packet = vec![UP];
        packet.extend(room.0.to_be_bytes());
        packet.extend(member.0.to_be_bytes());
        packet.extend(stream.to_be_bytes());
        packet.extend(seq.to_be_bytes());
        packet.extend(captured.to_be_bytes());
        packet.extend_from_slice(body);
        out.send(peer, Channel::Voice, packet);
        Ok(())
    }
}

impl Part for Streams {
    fn moved(&mut self, _now: Instant, m: Membership, _out: &mut Out) {
        let key = (m.room, m.member);
        if m.inside {
            self.members.insert(key, m.peer);
            return;
        }
        self.members.remove(&key);
        if self.role == Role::Client {
            self.sending.retain(|(room, _), _| *room != m.room);
            self.playing.retain(|(room, _, _), _| *room != m.room);
        } else {
            self.routes.retain(|(room, speaker, _), audience| {
                if *room != m.room {
                    return true;
                }
                audience.remove(&m.member);
                *speaker != m.member && !audience.is_empty()
            });
        }
    }

    fn receive(
        &mut self,
        now: Instant,
        from: PeerId,
        kind: u8,
        body: &[u8],
        out: &mut Out,
    ) -> Result<(), Violation> {
        let mut r = Reader(body);
        let room = RoomId(r.u16().ok_or(Violation)?);
        let member = MemberId(r.u32().ok_or(Violation)?);
        let speaker = match (self.role, kind) {
            (Role::Server, UP) => member,
            (Role::Client, DOWN) => MemberId(r.u32().ok_or(Violation)?),
            _ => return Err(Violation),
        };
        let stream = r.u16().ok_or(Violation)?;
        let number = r.u32().ok_or(Violation)?;
        let captured_us = u64::from_be_bytes(r.bytes(8).ok_or(Violation)?.try_into().unwrap());
        if !(1..=MAX_VOICE_BYTES).contains(&r.0.len()) {
            return Err(Violation);
        }
        // Media can arrive after a leave, even after the next join. The member
        // identifies the exact membership at this end, in either direction.
        match self.members.get(&(room, member)) {
            None => return Ok(()),
            Some(&peer) if peer != from => return Err(Violation),
            _ => {}
        }
        let key = (room, speaker, stream);
        if self.role == Role::Server {
            if let Some(audience) = self.routes.get(&key) {
                for &target in audience {
                    let peer = self.members[&(room, target)];
                    let mut packet = vec![DOWN];
                    packet.extend(room.0.to_be_bytes());
                    packet.extend(target.0.to_be_bytes());
                    packet.extend_from_slice(&body[2..]);
                    out.send(peer, Channel::Voice, packet);
                }
            }
            return Ok(());
        }
        if !self.playing.contains_key(&key) && self.playing.len() >= STREAMS {
            return Ok(());
        }
        let queue = self
            .playing
            .entry(key)
            .or_insert_with(|| Playout::new(now, captured_us));
        queue.insert(
            now,
            VoiceFrame {
                room,
                from: speaker,
                stream,
                number,
                captured_us,
                body: r.0.to_vec(),
                expires: now,
            },
        );
        Ok(())
    }

    fn tick(&mut self, now: Instant, out: &mut Out) -> Option<Instant> {
        let mut next = None;
        self.playing.retain(|_, q| {
            while let Some(entry) = q.frames.first_entry() {
                let (due, _) = entry.get();
                if *due > now {
                    break;
                }
                let (_, frame) = entry.remove();
                q.played = Some(frame.number);
                if now <= frame.expires {
                    out.event(Event::Voice(frame));
                }
            }
            let idle = q.last + IDLE;
            if idle <= now {
                return false;
            }
            let at = q.frames.first_key_value().map_or(idle, |(_, (at, _))| *at);
            next = Some(next.map_or(at, |old: Instant| old.min(at)));
            true
        });
        next
    }
}

struct Playout {
    anchor: Instant,
    origin: u64,
    last: Instant,
    played: Option<u32>,
    frames: BTreeMap<u32, (Instant, VoiceFrame)>,
}
impl Playout {
    fn new(now: Instant, origin: u64) -> Self {
        Self {
            anchor: now + DELAY,
            origin,
            last: now,
            played: None,
            frames: BTreeMap::new(),
        }
    }
    fn insert(&mut self, now: Instant, mut frame: VoiceFrame) {
        if self.frames.len() >= BUFFER || self.played.is_some_and(|n| frame.number <= n) {
            return;
        }
        // Use differences on a single capture clock. The hosts' clocks need
        // no common epoch. A peer cannot move the timer arbitrarily far ahead.
        let delta = Duration::from_micros(frame.captured_us.abs_diff(self.origin));
        let due = if frame.captured_us < self.origin {
            self.anchor.checked_sub(delta)
        } else {
            self.anchor.checked_add(delta)
        };
        let Some(due) = due else { return };
        if due < now || due > now + MAX_WAIT {
            return;
        }
        frame.expires = due + GRACE;
        if let std::collections::btree_map::Entry::Vacant(slot) = self.frames.entry(frame.number) {
            slot.insert((due, frame));
            self.last = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::{Link, World};

    const ROOM: RoomId = RoomId(9);
    const MIC: MemberId = MemberId(3);
    const EAR: MemberId = MemberId(4);

    fn join(s: &mut Streams, now: Instant, peer: PeerId, member: MemberId) {
        s.moved(
            now,
            Membership {
                room: ROOM,
                peer,
                member,
                inside: true,
            },
            &mut Out::default(),
        );
    }

    #[test]
    fn relay_checks_members_and_drops_unrouted_or_departed_audio() {
        let now = Instant::now();
        let mut server = Streams::new(Role::Server, &Limits::default());
        let mut client = Streams::new(Role::Client, &Limits::default());
        let mut out = Out::default();
        join(&mut server, now, PeerId(1), MIC);
        join(&mut client, now, PeerId(1), MIC);
        client
            .send(ROOM, 7, 0, &[0; MAX_VOICE_BYTES], &mut out)
            .unwrap();
        let (_, _, msg) = out.sends.pop().unwrap();
        let body = &msg[1..];
        assert_eq!(
            client.send(ROOM, 7, 0, &[0], &mut out),
            Err(VoiceError::InvalidFrame)
        );
        assert_eq!(
            server.route((ROOM, MIC, 7), [EAR].into()),
            Err(VoiceError::NotMember)
        );
        join(&mut server, now, PeerId(2), EAR);
        server.receive(now, PeerId(1), UP, body, &mut out).unwrap();
        assert!(out.sends.is_empty());
        server.route((ROOM, MIC, 7), [EAR].into()).unwrap();
        for n in 0..=20 {
            assert_eq!(
                server.receive(now, PeerId(1), UP, &body[..n], &mut out),
                Err(Violation)
            );
        }
        assert_eq!(
            server.receive(now, PeerId(2), UP, body, &mut out),
            Err(Violation)
        );
        assert_eq!(
            server.receive(now, PeerId(1), DOWN, body, &mut out),
            Err(Violation)
        );
        server.receive(now, PeerId(1), UP, body, &mut out).unwrap();
        let (target, channel, msg) = out.sends.pop().unwrap();
        assert_eq!(
            (target, channel, msg.len()),
            (PeerId(2), Channel::Voice, 2048)
        );
        server.moved(
            now,
            Membership {
                room: ROOM,
                peer: PeerId(2),
                member: EAR,
                inside: false,
            },
            &mut out,
        );
        server.receive(now, PeerId(1), UP, body, &mut out).unwrap();
        assert!(out.sends.is_empty());
        assert!(server.routes.is_empty());
    }

    #[test]
    fn playout_recovers_earlier_frames_and_skips_missed_deadlines() {
        let now = Instant::now();
        let mut client = Streams::new(Role::Client, &Limits::default());
        let mut out = Out::default();
        join(&mut client, now, PeerId(1), EAR);
        let deliver = |client: &mut Streams, n: u32, us: u64, at| {
            let mut data = vec![];
            data.extend(ROOM.0.to_be_bytes());
            data.extend(EAR.0.to_be_bytes());
            data.extend(MIC.0.to_be_bytes());
            data.extend(0u16.to_be_bytes());
            data.extend(n.to_be_bytes());
            data.extend(us.to_be_bytes());
            data.push(1);
            client
                .receive(at, PeerId(1), DOWN, &data, &mut Out::default())
                .unwrap();
        };
        for n in [1, 0, 1, 3, 4] {
            deliver(&mut client, n, n as u64 * 20_000, now);
        }
        deliver(&mut client, 5, u64::MAX, now);
        let ms = |x| now + Duration::from_millis(x);
        assert_eq!(client.tick(now, &mut out), Some(ms(40)));
        assert_eq!(client.tick(ms(40), &mut out), Some(ms(60)));
        assert_eq!(client.tick(ms(60), &mut out), Some(ms(100)));
        deliver(&mut client, 2, 40_000, ms(90));
        client.tick(ms(120), &mut out);
        let got: Vec<_> = out
            .events
            .iter()
            .map(|e| match e {
                Event::Voice(frame) => frame.number,
                _ => panic!(),
            })
            .collect();
        assert_eq!(got, [0, 1, 4]);
        assert_eq!(client.tick(ms(3000), &mut out), None);
        assert!(client.playing.is_empty());
    }

    #[test]
    fn routed_voice_stays_ordered_and_on_time_over_two_lossy_links() {
        for seed in [3, 11, 29] {
            let mut w = World::new(seed, 2, Link::bad(10));
            w.dial(1);
            assert!(w.run(Duration::from_secs(10), |w| {
                w.nodes[0].events.len() == 1 && !w.nodes[1].events.is_empty()
            }));
            w.dial(2);
            assert!(w.run(Duration::from_secs(10), |w| {
                w.nodes[0].events.len() == 2 && w.nodes[1..].iter().all(|n| !n.events.is_empty())
            }));
            // Dialing serially makes the first peer the speaker.
            let [server, one, two] = &mut w.nodes[..] else {
                unreachable!()
            };
            let Event::Connected { peer: p1, .. } = server.events[0] else {
                panic!()
            };
            let Event::Connected { peer: p2, .. } = server.events[1] else {
                panic!()
            };
            let now = w.now;
            server.hub.with(now, |parts, _, _| {
                join(&mut parts.streams, now, p1, MIC);
                join(&mut parts.streams, now, p2, EAR);
                parts.streams.route((ROOM, MIC, 1), [EAR].into()).unwrap();
            });
            for (node, member) in [(one, MIC), (two, EAR)] {
                node.hub.with(now, |parts, _, _| {
                    join(&mut parts.streams, now, PeerId(1), member)
                });
            }
            let mut got = vec![];
            for n in 0..115 {
                if n < 100 {
                    w.nodes[1].hub.with(w.now, |parts, _, out| {
                        parts
                            .streams
                            .send(ROOM, 1, n * 20_000, &[n as u8], out)
                            .unwrap();
                    });
                }
                w.run(Duration::from_millis(20), |w| {
                    for e in w.nodes[2].events.drain(..) {
                        if let Event::Voice(frame) = e {
                            assert!(frame.expires >= w.now);
                            assert_eq!(frame.from, MIC);
                            assert_eq!(frame.body, [frame.number as u8]);
                            got.push(frame.number);
                        }
                    }
                    false
                });
            }
            assert!(got.len() >= 45, "seed {seed} played {} frames", got.len());
            assert!(got.windows(2).all(|n| n[0] < n[1]));
        }
    }
}
