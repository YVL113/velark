//! Reliable room messages. A client calls [`Node::join`]. The server decides each
//! [`RoomEvent::JoinRequest`] with [`Node::accept`] or [`Node::refuse`]. Use the peer's
//! authenticated key and the application ticket when making that decision.
//!
//! A [`Room::send`] first reaches the server as [`RoomEvent::Message`]. The application
//! can inspect it before calling [`Room::send_to_others`]. The server sees the contents.
//! Both sides learn of membership changes through [`Event::Rooms`]. A client learns
//! only of its own membership.
//!
//! A session may have eight memberships including pending requests. A room holds 256
//! members. The server never reuses room or member identifiers. After 65,535 distinct
//! room lifetimes or 2^32 − 1 admissions, creating another would require a new node.
use crate::{
    Event, Limits, MemberId, Node, PeerId, Room, RoomId,
    hello::Agreed,
    part::{Membership, Out, Part, Role, Violation},
    wire::{Channel, Reader},
};
use std::{collections::BTreeMap, time::Instant};
use tokio::sync::oneshot;

const MAX_ROOMS: usize = 8;
const MAX_MEMBERS: usize = 256;
const MAX_NAME: usize = 64;
const MAX_TICKET: usize = 1024;
const MAX_BODY: usize = 64_000;

// Join requests and refusals travel on Control. The acceptance, leave and its
// confirmation are barriers on Messages. This keeps the first message behind
// the acceptance, and the last one ahead of departure in both directions.
const JOIN: u8 = 0x10;
const REFUSED: u8 = 0x11;
const ACCEPTED: u8 = 0x12;
const LEAVE: u8 = 0x13;
const LEFT: u8 = 0x14;
const MESSAGE: u8 = 0x15;

/// A pending request on this node. Only the first decision takes effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JoinId {
    peer: PeerId,
    id: u32,
}

/// Room events on a node.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RoomEvent {
    /// The server must decide whether to admit this peer.
    JoinRequest {
        request: JoinId,
        peer: PeerId,
        name: String,
        ticket: Vec<u8>,
    },
    /// A member was admitted. On a client, `peer` is the server.
    Joined {
        room: RoomId,
        peer: PeerId,
        member: MemberId,
    },
    /// A member left or lost its connection.
    Left {
        room: RoomId,
        peer: PeerId,
        member: MemberId,
    },
    /// The server checked the sender against its session before any relay.
    Message {
        /// The immediate peer. On a client this is the server.
        peer: PeerId,
        room: RoomId,
        from: MemberId,
        body: Vec<u8>,
    },
}

/// A local admission or send error, or the server's refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RoomError {
    Closed,
    WrongRole,
    InvalidName,
    TooLarge,
    AlreadyJoiningOrJoined,
    Full,
    /// Application code. The server also uses 255 for a full room.
    Refused(u8),
    /// The request was decided or its peer went away.
    StaleRequest,
    /// The room, membership or sender has gone away.
    NotMember,
}
impl std::fmt::Display for RoomError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "room operation failed: {self:?}")
    }
}
impl std::error::Error for RoomError {}
impl From<crate::Error> for RoomError {
    fn from(_: crate::Error) -> Self {
        Self::Closed
    }
}

impl Node {
    /// Ask to enter a room. Names use 1–64 UTF-8 bytes and tickets at most 1024 bytes.
    /// Cancelling this future does not undo a submitted join. Watch for
    /// [`RoomEvent::Joined`] and recover the handle with [`Node::room`].
    pub async fn join(&self, name: &str, ticket: &[u8]) -> Result<Room, RoomError> {
        if name.is_empty() || name.len() > MAX_NAME {
            return Err(RoomError::InvalidName);
        }
        if ticket.len() > MAX_TICKET {
            return Err(RoomError::TooLarge);
        }
        let (name, ticket) = (name.to_owned(), ticket.to_vec());
        let (reply, result) = oneshot::channel();
        self.handle
            .with(move |parts, _, out| parts.rooms.join(name, &ticket, reply, out))
            .await??;
        let (id, member) = result.await.map_err(|_| RoomError::Closed)??;
        Ok(Room {
            id,
            member: Some(member),
            handle: self.handle.clone(),
        })
    }

    /// Admit this peer, creating the room if necessary. A full room automatically refuses.
    pub async fn accept(&self, request: JoinId) -> Result<Room, RoomError> {
        let id = self
            .handle
            .with(move |parts, _, out| parts.rooms.accept(request, out))
            .await??;
        Ok(Room {
            id,
            member: None,
            handle: self.handle.clone(),
        })
    }

    /// Deny the request with an application code.
    pub async fn refuse(&self, request: JoinId, code: u8) -> Result<(), RoomError> {
        self.handle
            .with(move |parts, _, out| parts.rooms.refuse(request, code, out))
            .await?
    }

    /// Look up an active room, for example to handle a message.
    pub async fn room(&self, id: RoomId) -> Result<Room, RoomError> {
        let member = self
            .handle
            .with(move |parts, _, _| {
                let rooms = &mut parts.rooms;
                match rooms.role {
                    Role::Server if rooms.members.contains_key(&id) => Ok(None),
                    Role::Server => Err(RoomError::NotMember),
                    Role::Client => {
                        let (_, session) = rooms.server()?;
                        let seat = session.joined.get(&id).filter(|s| !s.leaving);
                        seat.map(|s| Some(s.member)).ok_or(RoomError::NotMember)
                    }
                }
            })
            .await??;
        Ok(Room {
            id,
            member,
            handle: self.handle.clone(),
        })
    }
}

impl Room {
    /// This client's member id, or `None` for a server handle.
    pub fn member(&self) -> Option<MemberId> {
        self.member
    }

    /// Queue one reliable message to the server.
    pub async fn send(&self, body: &[u8]) -> Result<(), RoomError> {
        if body.len() > MAX_BODY {
            return Err(RoomError::TooLarge);
        }
        let (room, member, body) = (
            self.id,
            self.member.ok_or(RoomError::WrongRole)?,
            body.to_vec(),
        );
        self.handle
            .with(move |parts, _, out| parts.rooms.send(room, member, Some(&body), out))
            .await?
    }

    /// Server only. Relay to every current member except the sender. If anyone's
    /// negotiated message limit is smaller, queue nothing and return `TooLarge`.
    pub async fn send_to_others(&self, from: MemberId, body: &[u8]) -> Result<(), RoomError> {
        if body.len() > MAX_BODY {
            return Err(RoomError::TooLarge);
        }
        let (room, body) = (self.id, body.to_vec());
        self.handle
            .with(move |parts, _, out| parts.rooms.relay(room, from, &body, out))
            .await?
    }

    /// Stop sending and request departure. Messages in flight can arrive until
    /// [`RoomEvent::Left`], after which the client can join again.
    pub async fn leave(&self) -> Result<(), RoomError> {
        let (room, member) = (self.id, self.member.ok_or(RoomError::WrongRole)?);
        self.handle
            .with(move |parts, _, out| parts.rooms.send(room, member, None, out))
            .await?
    }
}

type Reply = oneshot::Sender<Result<(RoomId, MemberId), RoomError>>;

struct Pending {
    name: String,
    reply: Option<Reply>,
}
struct Seat {
    name: String,
    member: MemberId,
    leaving: bool,
}
#[derive(Default)]
struct Session {
    max_message: usize,
    last_request: u32,
    pending: BTreeMap<u32, Pending>,
    joined: BTreeMap<RoomId, Seat>,
}
impl Session {
    fn check(&self, name: &str) -> Result<(), RoomError> {
        if self.joined.values().any(|seat| seat.name == name)
            || self.pending.values().any(|ask| ask.name == name)
        {
            return Err(RoomError::AlreadyJoiningOrJoined);
        }
        if self.pending.len() + self.joined.len() >= MAX_ROOMS {
            return Err(RoomError::Full);
        }
        Ok(())
    }
}

pub(crate) struct Rooms {
    role: Role,
    max_message: usize,
    sessions: BTreeMap<PeerId, Session>,
    // Only the server holds the directory. Empty rooms are removed.
    names: BTreeMap<String, RoomId>,
    members: BTreeMap<RoomId, BTreeMap<MemberId, PeerId>>,
    last_room: u16,
    last_member: u32,
}

fn header(kind: u8, room: RoomId, member: MemberId) -> Vec<u8> {
    let mut bytes = vec![kind];
    bytes.extend(room.0.to_be_bytes());
    bytes.extend(member.0.to_be_bytes());
    bytes
}
fn refused(out: &mut Out, request: JoinId, code: u8) {
    let mut bytes = vec![REFUSED];
    bytes.extend(request.id.to_be_bytes());
    bytes.push(code);
    out.send(request.peer, Channel::Control, bytes);
}

impl Rooms {
    pub(crate) fn channel(kind: u8) -> Option<u8> {
        match kind {
            JOIN | REFUSED => Some(Channel::Control as u8),
            ACCEPTED | LEAVE | LEFT | MESSAGE => Some(Channel::Messages as u8),
            _ => None,
        }
    }

    pub(crate) fn active(&mut self, id: RoomId, member: MemberId) -> bool {
        self.server().is_ok_and(|(_, s)| {
            s.joined
                .get(&id)
                .is_some_and(|seat| !seat.leaving && seat.member == member)
        })
    }

    pub fn new(role: Role, limits: &Limits) -> Self {
        Self {
            role,
            max_message: MAX_BODY.min(limits.message as usize),
            sessions: BTreeMap::new(),
            names: BTreeMap::new(),
            members: BTreeMap::new(),
            last_room: 0,
            last_member: 0,
        }
    }

    fn server(&mut self) -> Result<(PeerId, &mut Session), RoomError> {
        if self.role != Role::Client {
            return Err(RoomError::WrongRole);
        }
        let (&peer, session) = self.sessions.iter_mut().next().ok_or(RoomError::Closed)?;
        Ok((peer, session))
    }

    fn join(
        &mut self,
        name: String,
        ticket: &[u8],
        reply: Reply,
        out: &mut Out,
    ) -> Result<(), RoomError> {
        let (peer, session) = self.server()?;
        session.check(&name)?;
        let id = session.last_request.checked_add(1).ok_or(RoomError::Full)?;
        session.last_request = id;
        let mut bytes = vec![JOIN];
        bytes.extend(id.to_be_bytes());
        bytes.push(name.len() as u8);
        bytes.extend(name.as_bytes());
        bytes.extend(ticket);
        session.pending.insert(
            id,
            Pending {
                name,
                reply: Some(reply),
            },
        );
        out.send(peer, Channel::Control, bytes);
        Ok(())
    }

    fn decide(&mut self, request: JoinId) -> Result<String, RoomError> {
        if self.role != Role::Server {
            return Err(RoomError::WrongRole);
        }
        self.sessions
            .get_mut(&request.peer)
            .and_then(|s| s.pending.remove(&request.id))
            .map(|p| p.name)
            .ok_or(RoomError::StaleRequest)
    }

    fn refuse(&mut self, request: JoinId, code: u8, out: &mut Out) -> Result<(), RoomError> {
        self.decide(request)?;
        refused(out, request, code);
        Ok(())
    }

    fn accept(&mut self, request: JoinId, out: &mut Out) -> Result<RoomId, RoomError> {
        let name = self.decide(request)?;
        let existing = self.names.get(&name).copied();
        let full = existing.is_some_and(|id| self.members[&id].len() >= MAX_MEMBERS);
        if full
            || (existing.is_none() && self.last_room == u16::MAX)
            || self.last_member == u32::MAX
        {
            refused(out, request, 255);
            return Err(RoomError::Full);
        }
        let room = *self.names.entry(name.clone()).or_insert_with(|| {
            self.last_room += 1;
            RoomId(self.last_room)
        });
        self.last_member += 1;
        let member = MemberId(self.last_member);
        self.members
            .entry(room)
            .or_default()
            .insert(member, request.peer);
        let mut bytes = header(ACCEPTED, room, member);
        bytes.extend(request.id.to_be_bytes());
        out.send(request.peer, Channel::Messages, bytes);
        self.enter(request.peer, room, member, name, out);
        Ok(room)
    }

    fn enter(&mut self, peer: PeerId, room: RoomId, member: MemberId, name: String, out: &mut Out) {
        let session = self.sessions.get_mut(&peer).unwrap();
        session.joined.insert(
            room,
            Seat {
                name,
                member,
                leaving: false,
            },
        );
        out.moved(Membership {
            room,
            peer,
            member,
            inside: true,
        });
        out.event(Event::Rooms(RoomEvent::Joined { room, peer, member }));
    }

    fn exit(&mut self, peer: PeerId, room: RoomId, seat: Seat, out: &mut Out) {
        let member = seat.member;
        if let Some(members) = self.members.get_mut(&room) {
            members.remove(&member);
            if members.is_empty() {
                self.members.remove(&room);
                self.names.remove(&seat.name);
            }
        }
        out.moved(Membership {
            room,
            peer,
            member,
            inside: false,
        });
        out.event(Event::Rooms(RoomEvent::Left { room, peer, member }));
    }

    fn send(
        &mut self,
        room: RoomId,
        member: MemberId,
        body: Option<&[u8]>,
        out: &mut Out,
    ) -> Result<(), RoomError> {
        let (peer, session) = self.server()?;
        let seat = session
            .joined
            .get_mut(&room)
            .filter(|s| s.member == member && !s.leaving)
            .ok_or(RoomError::NotMember)?;
        let bytes = if let Some(body) = body {
            if body.len() > session.max_message {
                return Err(RoomError::TooLarge);
            }
            let mut bytes = header(MESSAGE, room, member);
            bytes.extend(body);
            bytes
        } else {
            seat.leaving = true;
            header(LEAVE, room, member)
        };
        out.send(peer, Channel::Messages, bytes);
        Ok(())
    }

    fn relay(
        &self,
        room: RoomId,
        from: MemberId,
        body: &[u8],
        out: &mut Out,
    ) -> Result<(), RoomError> {
        if self.role != Role::Server {
            return Err(RoomError::WrongRole);
        }
        let members = self
            .members
            .get(&room)
            .filter(|m| m.contains_key(&from))
            .ok_or(RoomError::NotMember)?;
        let others = members
            .iter()
            .filter(|(id, _)| **id != from)
            .map(|(_, &peer)| peer);
        if others
            .clone()
            .any(|peer| body.len() > self.sessions[&peer].max_message)
        {
            return Err(RoomError::TooLarge);
        }
        let mut bytes = header(MESSAGE, room, from);
        bytes.extend(body);
        for peer in others {
            out.send(peer, Channel::Messages, bytes.clone());
        }
        Ok(())
    }
}

impl Part for Rooms {
    fn came(&mut self, _: Instant, peer: PeerId, agreed: &Agreed, _: &mut Out) {
        self.sessions.insert(
            peer,
            Session {
                max_message: MAX_BODY.min(agreed.message as usize),
                ..Session::default()
            },
        );
    }

    fn gone(&mut self, _: Instant, peer: PeerId, out: &mut Out) {
        if let Some(session) = self.sessions.remove(&peer) {
            for (room, seat) in session.joined {
                self.exit(peer, room, seat, out);
            }
            // Dropping pending replies wakes client joins with Closed.
        }
    }

    fn receive(
        &mut self,
        _: Instant,
        peer: PeerId,
        kind: u8,
        body: &[u8],
        out: &mut Out,
    ) -> Result<(), Violation> {
        let session = self.sessions.get_mut(&peer).ok_or(Violation)?;
        let mut r = Reader(body);
        if kind == JOIN && self.role == Role::Server {
            let id = r.u32().ok_or(Violation)?;
            let len = r.u8().ok_or(Violation)? as usize;
            if id <= session.last_request || !(1..=MAX_NAME).contains(&len) {
                return Err(Violation);
            }
            let name =
                std::str::from_utf8(r.bytes(len).ok_or(Violation)?).map_err(|_| Violation)?;
            let ticket = r.0;
            if ticket.len() > MAX_TICKET {
                return Err(Violation);
            }
            session.check(name).map_err(|_| Violation)?;
            session.last_request = id;
            session.pending.insert(
                id,
                Pending {
                    name: name.into(),
                    reply: None,
                },
            );
            out.event(Event::Rooms(RoomEvent::JoinRequest {
                request: JoinId { peer, id },
                peer,
                name: name.into(),
                ticket: ticket.to_vec(),
            }));
            return Ok(());
        }
        if kind == REFUSED && self.role == Role::Client && body.len() == 5 {
            let id = r.u32().ok_or(Violation)?;
            let code = r.u8().ok_or(Violation)?;
            let reply = session
                .pending
                .remove(&id)
                .and_then(|p| p.reply)
                .ok_or(Violation)?;
            let _ = reply.send(Err(RoomError::Refused(code)));
            return Ok(());
        }

        let room = RoomId(r.u16().filter(|id| *id != 0).ok_or(Violation)?);
        let member = MemberId(r.u32().filter(|id| *id != 0).ok_or(Violation)?);
        if kind == ACCEPTED && self.role == Role::Client && r.0.len() == 4 {
            let id = r.u32().ok_or(Violation)?;
            if session.joined.contains_key(&room) || member.0 <= self.last_member {
                return Err(Violation);
            }
            let pending = session.pending.remove(&id).ok_or(Violation)?;
            let reply = pending.reply.ok_or(Violation)?;
            self.last_member = member.0;
            self.enter(peer, room, member, pending.name, out);
            let _ = reply.send(Ok((room, member)));
            return Ok(());
        }
        let seat = session.joined.get(&room).ok_or(Violation)?;
        if kind == MESSAGE && r.0.len() <= self.max_message {
            // Never use a client-provided member id as the relay source.
            let from = match self.role {
                Role::Server if seat.member == member => seat.member,
                Role::Client if seat.member != member => member,
                _ => return Err(Violation),
            };
            out.event(Event::Rooms(RoomEvent::Message {
                peer,
                room,
                from,
                body: r.0.to_vec(),
            }));
            return Ok(());
        }
        if seat.member != member || !r.0.is_empty() {
            return Err(Violation);
        }
        match (self.role, kind) {
            (Role::Server, LEAVE) => out.send(peer, Channel::Messages, header(LEFT, room, member)),
            (Role::Client, LEFT) if seat.leaving => {}
            _ => return Err(Violation),
        }
        let seat = session.joined.remove(&room).ok_or(Violation)?;
        self.exit(peer, room, seat, out);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Identity, Reason,
        sim::{Link, World},
    };
    use std::time::Duration;

    const LONG: Duration = Duration::from_secs(30);

    fn join(w: &mut World, i: usize) -> (RoomId, MemberId) {
        let (tx, mut rx) = oneshot::channel();
        w.nodes[i].hub.with(w.now, |parts, _, out| {
            parts.rooms.join("lobby".into(), b"hello", tx, out).unwrap()
        });
        assert!(w.run(LONG, |w| matches!(
            w.nodes[0].events.last(),
            Some(Event::Rooms(RoomEvent::JoinRequest { .. }))
        )));
        let Some(Event::Rooms(RoomEvent::JoinRequest { request, .. })) = w.nodes[0].events.pop()
        else {
            unreachable!();
        };
        w.nodes[0].hub.with(w.now, |parts, _, out| {
            parts.rooms.accept(request, out).unwrap()
        });
        assert!(w.run(LONG, |_| !rx.is_empty()));
        rx.try_recv().unwrap().unwrap()
    }

    fn pair(seed: u64) -> World {
        let mut w = World::new(seed, 2, Link::bad(20));
        w.dial(1);
        w.dial(2);
        assert!(w.run(LONG, |w| w.nodes.iter().all(|n| !n.events.is_empty())));
        w
    }

    #[test]
    fn ordered_messages_survive_loss_repeats_and_a_leave() {
        for seed in 1..=6 {
            let mut w = pair(seed);
            let (room, a) = join(&mut w, 1);
            let (same, b) = join(&mut w, 2);
            assert_eq!(room, same);
            assert_ne!(a, b);
            w.nodes[1].hub.with(w.now, |parts, _, out| {
                for n in 0..12 {
                    parts.rooms.send(room, a, Some(&[n]), out).unwrap();
                }
            });
            let messages = |w: &World, i: usize| {
                w.nodes[i]
                    .events
                    .iter()
                    .filter_map(|e| match e {
                        Event::Rooms(RoomEvent::Message { from, body, .. }) => {
                            assert_eq!(*from, a);
                            Some(body[0])
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            assert!(w.run(LONG, |w| messages(w, 0).len() == 12));
            let arrived = messages(&w, 0);
            assert_eq!(arrived, (0..12).collect::<Vec<_>>());
            w.nodes[0].hub.with(w.now, |parts, _, out| {
                for &n in &arrived {
                    parts.rooms.relay(room, a, &[n], out).unwrap();
                }
            });
            // The leave confirmation must follow all twelve messages on the wire.
            w.nodes[2].hub.with(w.now, |parts, _, out| {
                parts.rooms.send(room, b, None, out).unwrap()
            });
            assert!(w.run(LONG, |w| matches!(
                w.nodes[2].events.last(),
                Some(Event::Rooms(RoomEvent::Left { .. }))
            )));
            assert_eq!(messages(&w, 2), arrived);
            assert!(messages(&w, 1).is_empty());
            let (again, fresh) = join(&mut w, 2);
            assert_eq!(again, room);
            assert_ne!(fresh, b);
            w.nodes[2].hub.with(w.now, |parts, _, out| {
                assert_eq!(
                    parts.rooms.send(room, b, Some(b"stale"), out),
                    Err(RoomError::NotMember)
                );
            });
        }
    }

    #[test]
    fn forged_sender_disconnects_only_the_offender() {
        let mut w = pair(81);
        let (room, a) = join(&mut w, 1);
        let (_, b) = join(&mut w, 2);
        w.nodes[1]
            .hub
            .inject(Channel::Messages, &header(MESSAGE, room, b));
        assert!(w.run(LONG, |w| w.nodes[0].events.iter().any(|e| matches!(
            e,
            Event::Disconnected {
                reason: Reason::Violation,
                ..
            }
        ))));
        let events = &w.nodes[0].events;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::Rooms(RoomEvent::Left {member, ..}) if *member == a))
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Event::Rooms(RoomEvent::Message { .. })))
        );
        assert_eq!(w.nodes[0].hub.sessions(), 1);
    }

    #[test]
    fn requests_are_bounded_and_cannot_be_replayed() {
        let limits = Limits::default();
        let mut rooms = Rooms::new(Role::Server, &limits);
        let mut out = Out::default();
        let peer = PeerId(1);
        let now = Instant::now();
        let hello = crate::hello::Hello::new(&limits);
        rooms.came(now, peer, &hello.agree(&hello).unwrap(), &mut out);
        let mut receive = |body: &[u8]| rooms.receive(now, peer, JOIN, body, &mut out);
        for bad in [
            &b""[..],
            b"\0\0\0\x01\0",
            b"\0\0\0\x01\x01\xff",
            b"\0\0\0\x01\x02a",
        ] {
            assert_eq!(receive(bad), Err(Violation));
        }
        let mut huge = b"\0\0\0\x01\x01a".to_vec();
        huge.extend([0; MAX_TICKET + 1]);
        assert_eq!(receive(&huge), Err(Violation));
        for id in 1..=MAX_ROOMS as u8 {
            receive(&[0, 0, 0, id, 1, id]).unwrap();
        }
        assert_eq!(receive(&[0, 0, 0, 9, 1, 9]), Err(Violation));
        assert_eq!(out.events.len(), MAX_ROOMS);
        let first = JoinId { peer, id: 1 };
        rooms.refuse(first, 9, &mut out).unwrap();
        assert_eq!(rooms.accept(first, &mut out), Err(RoomError::StaleRequest));
        assert_eq!(
            rooms.receive(now, peer, JOIN, &[0, 0, 0, 1, 1, 1], &mut out),
            Err(Violation)
        );
    }

    #[test]
    fn full_room_refuses_without_leaking_a_slot_and_relay_checks_every_limit() {
        let mut rooms = Rooms::new(Role::Server, &Limits::default());
        let mut out = Out::default();
        let now = Instant::now();
        let mut hello = crate::hello::Hello::new(&Limits::default());
        let mut joined = None;
        for i in 1..=MAX_MEMBERS + 1 {
            let peer = PeerId(i as u64);
            hello.message = if i == MAX_MEMBERS { 1 } else { 2 };
            rooms.came(now, peer, &hello.agree(&hello).unwrap(), &mut out);
            rooms
                .receive(now, peer, JOIN, &[0, 0, 0, 1, 1, b'a'], &mut out)
                .unwrap();
            let admission = rooms.accept(JoinId { peer, id: 1 }, &mut out);
            if i <= MAX_MEMBERS {
                joined = Some(admission.unwrap());
            } else {
                assert_eq!(admission, Err(RoomError::Full));
                assert!(rooms.sessions[&peer].pending.is_empty());
                assert!(rooms.sessions[&peer].joined.is_empty());
                assert_eq!(out.sends.last().unwrap().2, [REFUSED, 0, 0, 0, 1, 255]);
            }
        }
        let room = joined.unwrap();
        let from = rooms.sessions[&PeerId(1)].joined[&room].member;
        out.sends.clear();
        assert_eq!(
            rooms.relay(room, from, b"ab", &mut out),
            Err(RoomError::TooLarge)
        );
        assert!(out.sends.is_empty());
        rooms.gone(now, PeerId(MAX_MEMBERS as u64), &mut out);
        rooms.relay(room, from, b"ab", &mut out).unwrap();
        assert_eq!(out.sends.len(), MAX_MEMBERS - 2);
    }

    async fn request(host: &mut Node) -> JoinId {
        loop {
            if let Event::Rooms(RoomEvent::JoinRequest {
                request,
                name,
                ticket,
                ..
            }) = host.next().await.unwrap()
            {
                assert_eq!(name, "chat");
                assert_eq!(ticket, b"invite");
                return request;
            }
        }
    }

    #[tokio::test]
    async fn real_socket_admission_rejection_and_message_limits() {
        tokio::time::timeout(LONG, async {
            let server = Identity::generate().unwrap();
            let guest = Identity::generate().unwrap();
            let key = server.public();
            let limits = Limits {
                message: 3,
                ..Limits::default()
            };
            let mut host = Node::listen(
                "127.0.0.1:0".parse().unwrap(),
                server,
                [guest.public()],
                limits,
            )
            .await
            .unwrap();
            let client = Node::connect(host.local_addr(), key, guest, Limits::default())
                .await
                .unwrap();
            let (denied, ()) = tokio::join!(client.join("chat", b"invite"), async {
                let ask = request(&mut host).await;
                host.refuse(ask, 42).await.unwrap();
            });
            assert!(matches!(denied, Err(RoomError::Refused(42))));
            let (joined, room) = tokio::join!(client.join("chat", b"invite"), async {
                let ask = request(&mut host).await;
                host.accept(ask).await.unwrap()
            });
            let joined = joined.unwrap();
            assert_eq!(room.id(), joined.id());
            assert_eq!(
                client.room(room.id()).await.unwrap().member(),
                joined.member()
            );
            assert_eq!(joined.send(b"four").await, Err(RoomError::TooLarge));
            joined.send(b"hey").await.unwrap();
            joined.leave().await.unwrap();
            assert_eq!(joined.send(b"x").await, Err(RoomError::NotMember));
            assert!(matches!(
                host.next().await.unwrap(),
                Event::Rooms(RoomEvent::Joined { .. })
            ));
            assert_eq!(
                host.next().await.unwrap(),
                Event::Rooms(RoomEvent::Message {
                    peer: PeerId(1),
                    room: room.id(),
                    from: joined.member().unwrap(),
                    body: b"hey".to_vec()
                })
            );
            assert!(matches!(
                host.next().await.unwrap(),
                Event::Rooms(RoomEvent::Left { .. })
            ));
            assert!(matches!(
                host.room(room.id()).await,
                Err(RoomError::NotMember)
            ));
        })
        .await
        .unwrap();
    }
}
