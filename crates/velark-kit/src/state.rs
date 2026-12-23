//! Server-owned room state. Only the latest value of each key matters.
//!
//! After joining, the client asks for a snapshot on the reliable bulk channel.
//! This prevents a snapshot overtaking the join result. It acknowledges each
//! page before the next is sent, then installs the entire snapshot at once.
//! The server keeps at most one snapshot in flight per session.
//!
//! At 20 Hz, the server sends each member the final values of keys changed
//! since its last acknowledgement. Both updates and acknowledgements may be
//! lost or reordered. A gap beyond the last 4096 edits or a delta too large
//! for one update causes another snapshot. Leaving the last membership drops
//! the room's state.
//!
//! All kinds start with room (u16) and recipient member (u32), big endian.
//! Updates carry base and new ticks (u64), acknowledgements the applied tick.
//! Snapshot pages carry a tick (u64), page index (u16) and final flag (u8).
//! Page acknowledgements echo the tick and index. Entries run to the end of
//! the message in increasing key order, each a key (u32), byte length (u16)
//! and value. Length 0xffff means deletion in an update.

use crate::{
    Event, MemberId, PeerId, Room, RoomId,
    hello::Limits,
    part::{Membership, Out, Part, Role, Violation},
    wire::{Channel, Reader},
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ops::Bound::{Excluded, Unbounded},
    sync::Arc,
    time::{Duration, Instant},
};

const UPDATE: u8 = 0x20;
const ACK: u8 = 0x21;
const PAGE: u8 = 0x22;
const READY: u8 = 0x23;
const PAGE_ACK: u8 = 0x24;
const REMOVED: u16 = u16::MAX;
const MAX_VALUE: usize = 1024;
const MAX_KEYS: usize = 4096;
const MAX_BYTES: usize = 1 << 20;
const HISTORY: usize = 4096;
const PERIOD: Duration = Duration::from_millis(50);
// Eight rooms can share the 64 KiB state queue in one tick.
const UPDATE_SIZE: usize = 8 << 10;
const PAGE_SIZE: usize = 60 << 10;

/// A consistent view. Use [Room::state] again to see newer changes.
pub type Values = BTreeMap<u32, Vec<u8>>;

/// Notification for a client. Read [Room::state] for the newest complete view,
/// which may already include later changes when this notification is handled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StateEvent {
    pub room: RoomId,
    pub member: MemberId,
    pub tick: u64,
    /// The client replaced its entire view, including on first join.
    pub resynced: bool,
}

/// Failure of a room state operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum StateError {
    Closed,
    NoRoom,
    WaitingForSnapshot,
    ReadOnly,
    ValueTooLarge,
    Full,
}
impl std::fmt::Display for StateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Closed => "the node has stopped",
            Self::NoRoom => "the room has no membership here",
            Self::WaitingForSnapshot => "waiting for the first snapshot",
            Self::ReadOnly => "only the server can change room state",
            Self::ValueTooLarge => "a value exceeds 1024 bytes",
            Self::Full => "room state limit reached",
        })
    }
}
impl std::error::Error for StateError {}

impl Room {
    /// Set a value on the server. Each room has up to 4096 keys and 1 MiB
    /// of values. Each value may contain up to 1024 bytes, including zero.
    pub async fn set_state(&self, key: u32, value: &[u8]) -> Result<(), StateError> {
        if value.len() > MAX_VALUE {
            return Err(StateError::ValueTooLarge);
        }
        self.edit(key, Some(value.to_vec())).await
    }

    /// Remove a key on the server. Removing a missing key does nothing.
    pub async fn remove_state(&self, key: u32) -> Result<(), StateError> {
        self.edit(key, None).await
    }

    async fn edit(&self, key: u32, value: Option<Vec<u8>>) -> Result<(), StateError> {
        let id = self.id;
        self.handle
            .with(move |parts, now, _| parts.state.edit(now, id, key, value))
            .await
            .map_err(|_| StateError::Closed)?
    }

    /// Read all keys as of the latest complete update or snapshot.
    pub async fn state(&self) -> Result<Arc<Values>, StateError> {
        let (id, member) = (self.id, self.member);
        self.handle
            .with(move |parts, _, _| {
                if member.is_some_and(|m| !parts.rooms.active(id, m)) {
                    return Err(StateError::NoRoom);
                }
                parts.state.view(id)
            })
            .await
            .map_err(|_| StateError::Closed)?
    }
}

#[derive(Default)]
struct Source {
    values: Arc<Values>,
    bytes: usize,
    tick: u64,
    // The index from the back is the age in ticks. Values live only in the map.
    history: VecDeque<u32>,
}

impl Source {
    fn edit(&mut self, key: u32, value: Option<Vec<u8>>) -> Result<(), StateError> {
        let old = self.values.get(&key);
        if old == value.as_ref() {
            return Ok(());
        }
        let bytes = self.bytes - old.map_or(0, Vec::len) + value.as_ref().map_or(0, Vec::len);
        if (old.is_none() && self.values.len() == MAX_KEYS) || bytes > MAX_BYTES {
            return Err(StateError::Full);
        }
        self.tick = self.tick.checked_add(1).ok_or(StateError::Full)?;
        self.bytes = bytes;
        if let Some(value) = value {
            Arc::make_mut(&mut self.values).insert(key, value);
        } else {
            Arc::make_mut(&mut self.values).remove(&key);
        }
        if self.history.len() == HISTORY {
            self.history.pop_front();
        }
        self.history.push_back(key);
        Ok(())
    }

    fn delta(&self, room: RoomId, member: MemberId, base: u64) -> Option<Vec<u8>> {
        let age = usize::try_from(self.tick.checked_sub(base)?).ok()?;
        if age > self.history.len() {
            return None;
        }
        let keys: BTreeSet<_> = self.history.iter().rev().take(age).copied().collect();
        let mut msg = header(UPDATE, room, member);
        msg.extend(base.to_be_bytes());
        msg.extend(self.tick.to_be_bytes());
        for key in keys {
            entry(&mut msg, key, self.values.get(&key));
            if msg.len() > UPDATE_SIZE {
                return None;
            }
        }
        Some(msg)
    }
}

fn header(kind: u8, room: RoomId, member: MemberId) -> Vec<u8> {
    let mut msg = vec![kind];
    msg.extend(room.0.to_be_bytes());
    msg.extend(member.0.to_be_bytes());
    msg
}

fn entry(msg: &mut Vec<u8>, key: u32, value: Option<&Vec<u8>>) {
    msg.extend(key.to_be_bytes());
    msg.extend(value.map_or(REMOVED, |v| v.len() as u16).to_be_bytes());
    if let Some(bytes) = value {
        msg.extend(bytes);
    }
}

// Hold a consistent view even if more edits arrive between pages.
struct Snapshot {
    values: Arc<Values>,
    tick: u64,
    index: u16,
    last: Option<u32>,
    done: bool,
}
impl Snapshot {
    fn page(&mut self, room: RoomId, member: MemberId) -> Vec<u8> {
        let mut msg = header(PAGE, room, member);
        msg.extend(self.tick.to_be_bytes());
        msg.extend(self.index.to_be_bytes());
        let flag = msg.len();
        msg.push(0);
        let start = self.last.map_or(Unbounded, Excluded);
        for (&key, value) in self.values.range((start, Unbounded)) {
            if msg.len() + 6 + value.len() > PAGE_SIZE {
                return msg;
            }
            entry(&mut msg, key, Some(value));
            self.last = Some(key);
        }
        self.done = true;
        msg[flag] = 1;
        msg
    }
}

struct Subscriber {
    member: MemberId,
    ready: bool,
    base: Option<u64>,
    offered: u64,
    snapshot: Option<Snapshot>,
}

#[derive(Default)]
struct Published {
    source: Source,
    readers: BTreeMap<PeerId, Subscriber>,
}

#[derive(Default)]
struct Server {
    rooms: BTreeMap<RoomId, Published>,
    // Front owns the transfer until the last acknowledgement or a leave.
    queue: BTreeMap<PeerId, VecDeque<RoomId>>,
    next: Option<Instant>,
}

impl Server {
    fn publish(&mut self, now: Instant, out: &mut Out) {
        self.next = None;
        for (&id, room) in &mut self.rooms {
            let src = &room.source;
            for (&peer, sub) in &mut room.readers {
                if !sub.ready || sub.snapshot.is_some() || sub.base == Some(src.tick) {
                    continue;
                }
                if !self.queue.get(&peer).is_some_and(|q| q.contains(&id))
                    && let Some(delta) = sub.base.and_then(|base| src.delta(id, sub.member, base))
                {
                    sub.offered = src.tick;
                    out.send(peer, Channel::State, delta);
                    self.next = Some(now + PERIOD);
                    continue;
                }
                let queue = self.queue.entry(peer).or_default();
                if !queue.contains(&id) {
                    queue.push_back(id);
                }
                if queue.front() == Some(&id) {
                    let mut snap = Snapshot {
                        values: src.values.clone(),
                        tick: src.tick,
                        index: 0,
                        last: None,
                        done: false,
                    };
                    out.send(peer, Channel::Bulk, snap.page(id, sub.member));
                    sub.snapshot = Some(snap);
                }
            }
        }
    }

    fn receive(
        &mut self,
        now: Instant,
        m: Membership,
        kind: u8,
        mut r: Reader<'_>,
        out: &mut Out,
    ) -> Result<(), Violation> {
        let room = m.room;
        // Control can overtake a previous membership's last acknowledgement.
        let Some(sub) = self
            .rooms
            .get_mut(&room)
            .and_then(|s| s.readers.get_mut(&m.peer))
            .filter(|s| s.member == m.member)
        else {
            return Ok(());
        };
        match kind {
            READY if !sub.ready && r.0.is_empty() => {
                sub.ready = true;
                self.next.get_or_insert(now + PERIOD);
            }
            ACK if r.0.len() == 8 => {
                let tick = number(&mut r)?;
                // A stale delta may prompt a repeat ACK for a just-applied
                // snapshot before the reliable page ACK reaches this side.
                if sub.snapshot.as_ref().is_some_and(|snap| tick <= snap.tick) {
                    return Ok(());
                }
                if tick > sub.offered || tick == 0 {
                    return Err(Violation);
                }
                if let Some(base) = &mut sub.base {
                    *base = (*base).max(tick);
                }
            }
            PAGE_ACK if r.0.len() == 10 => {
                let snap = sub.snapshot.as_mut().ok_or(Violation)?;
                if number(&mut r)? != snap.tick || r.u16() != Some(snap.index) {
                    return Err(Violation);
                }
                if snap.done {
                    sub.base = Some(snap.tick);
                    sub.offered = snap.tick;
                    sub.snapshot = None;
                    self.queue.get_mut(&m.peer).unwrap().pop_front();
                    self.next.get_or_insert(now + PERIOD);
                } else {
                    snap.index += 1;
                    out.send(m.peer, Channel::Bulk, snap.page(room, sub.member));
                }
            }
            _ => return Err(Violation),
        }
        Ok(())
    }
}

fn number(r: &mut Reader<'_>) -> Result<u64, Violation> {
    Ok(u64::from_be_bytes(
        r.bytes(8).ok_or(Violation)?.try_into().unwrap(),
    ))
}

#[derive(Default)]
struct Pending {
    tick: u64,
    index: u16,
    bytes: usize,
    values: Values,
}

struct Replica {
    peer: PeerId,
    member: MemberId,
    tick: Option<u64>,
    bytes: usize,
    values: Arc<Values>,
    pending: Option<Pending>,
}

impl Replica {
    fn page(&mut self, mut r: Reader<'_>, m: Membership, out: &mut Out) -> Result<(), Violation> {
        let tick = number(&mut r)?;
        let index = r.u16().ok_or(Violation)?;
        let done = match r.u8() {
            Some(0) => false,
            Some(1) => true,
            _ => return Err(Violation),
        };
        let p = self.pending.get_or_insert_with(|| Pending {
            tick,
            ..Pending::default()
        });
        if self.tick.is_some_and(|base| tick <= base)
            || tick != p.tick
            || index != p.index
            || (r.0.is_empty() && (!done || index != 0))
        {
            return Err(Violation);
        }
        while !r.0.is_empty() {
            let (key, value) = read_entry(&mut r)?;
            let value = value.ok_or(Violation)?;
            p.bytes += value.len();
            if p.values.len() == MAX_KEYS
                || p.bytes > MAX_BYTES
                || p.values
                    .last_key_value()
                    .is_some_and(|(&last, _)| key <= last)
            {
                return Err(Violation);
            }
            p.values.insert(key, value.to_vec());
        }
        p.index += 1;
        if done {
            self.bytes = p.bytes;
            self.values = Arc::new(self.pending.take().unwrap().values);
            self.applied(m, tick, true, out);
        }
        let mut ack = header(PAGE_ACK, m.room, m.member);
        ack.extend(tick.to_be_bytes());
        ack.extend(index.to_be_bytes());
        out.send(m.peer, Channel::Bulk, ack);
        Ok(())
    }

    fn update(&mut self, mut r: Reader<'_>, m: Membership, out: &mut Out) -> Result<(), Violation> {
        let base = number(&mut r)?;
        let tick = number(&mut r)?;
        let current = self.tick.ok_or(Violation)?;
        if base >= tick || base > current || r.0.is_empty() {
            return Err(Violation);
        }
        let mut edits = BTreeMap::new();
        while !r.0.is_empty() {
            let (key, value) = read_entry(&mut r)?;
            if edits.last_key_value().is_some_and(|(&last, _)| key <= last) {
                return Err(Violation);
            }
            edits.insert(key, value);
        }
        if self.pending.is_some() {
            return Ok(());
        }
        if current == base {
            let mut keys = self.values.len();
            let mut bytes = self.bytes;
            for (key, change) in &edits {
                if let Some(old) = self.values.get(key) {
                    keys -= 1;
                    bytes -= old.len();
                }
                if let Some(value) = change {
                    keys += 1;
                    bytes += value.len();
                }
            }
            if keys > MAX_KEYS || bytes > MAX_BYTES {
                return Err(Violation);
            }
            self.bytes = bytes;
            let values = Arc::make_mut(&mut self.values);
            for (key, change) in edits {
                match change {
                    Some(value) => values.insert(key, value.to_vec()),
                    None => values.remove(&key),
                };
            }
            self.applied(m, tick, false, out);
        }
        // An earlier ACK may have been lost. Repeat it even for a stale delta.
        let mut ack = header(ACK, m.room, m.member);
        ack.extend(self.tick.unwrap().to_be_bytes());
        out.send(m.peer, Channel::State, ack);
        Ok(())
    }

    fn applied(&mut self, m: Membership, tick: u64, resynced: bool, out: &mut Out) {
        self.tick = Some(tick);
        out.event(Event::State(StateEvent {
            room: m.room,
            member: m.member,
            tick,
            resynced,
        }));
    }
}

fn read_entry<'a>(r: &mut Reader<'a>) -> Result<(u32, Option<&'a [u8]>), Violation> {
    let key = r.u32().ok_or(Violation)?;
    match r.u16().ok_or(Violation)? {
        REMOVED => Ok((key, None)),
        len if len as usize <= MAX_VALUE => {
            Ok((key, Some(r.bytes(len as usize).ok_or(Violation)?)))
        }
        _ => Err(Violation),
    }
}

enum Side {
    Server(Server),
    Client(BTreeMap<RoomId, Replica>),
}

pub(crate) struct State(Side);
impl State {
    pub(crate) fn channel(kind: u8) -> Option<u8> {
        match kind {
            UPDATE | ACK => Some(Channel::State as u8),
            READY | PAGE | PAGE_ACK => Some(Channel::Bulk as u8),
            _ => None,
        }
    }

    pub fn new(role: Role, _limits: &Limits) -> Self {
        Self(match role {
            Role::Server => Side::Server(Server::default()),
            Role::Client => Side::Client(BTreeMap::new()),
        })
    }

    fn edit(
        &mut self,
        now: Instant,
        id: RoomId,
        key: u32,
        value: Option<Vec<u8>>,
    ) -> Result<(), StateError> {
        let Side::Server(server) = &mut self.0 else {
            return Err(StateError::ReadOnly);
        };
        let room = server.rooms.get_mut(&id).ok_or(StateError::NoRoom)?;
        room.source.edit(key, value)?;
        server.next.get_or_insert(now + PERIOD);
        Ok(())
    }

    fn view(&self, id: RoomId) -> Result<Arc<Values>, StateError> {
        match &self.0 {
            Side::Server(s) => Ok(s
                .rooms
                .get(&id)
                .ok_or(StateError::NoRoom)?
                .source
                .values
                .clone()),
            Side::Client(rooms) => {
                let room = rooms.get(&id).ok_or(StateError::NoRoom)?;
                room.tick.ok_or(StateError::WaitingForSnapshot)?;
                Ok(room.values.clone())
            }
        }
    }
}

impl Part for State {
    fn moved(&mut self, now: Instant, m: Membership, out: &mut Out) {
        match &mut self.0 {
            Side::Server(s) if m.inside => {
                s.rooms.entry(m.room).or_default().readers.insert(
                    m.peer,
                    Subscriber {
                        member: m.member,
                        ready: false,
                        base: None,
                        offered: 0,
                        snapshot: None,
                    },
                );
            }
            Side::Server(s) => {
                if let Some(room) = s.rooms.get_mut(&m.room) {
                    room.readers.remove(&m.peer);
                    if room.readers.is_empty() {
                        s.rooms.remove(&m.room);
                    }
                }
                if let Some(queue) = s.queue.get_mut(&m.peer) {
                    queue.retain(|id| *id != m.room);
                    if queue.is_empty() {
                        s.queue.remove(&m.peer);
                    }
                    s.next.get_or_insert(now + PERIOD);
                }
            }
            Side::Client(rooms) if m.inside => {
                rooms.insert(
                    m.room,
                    Replica {
                        peer: m.peer,
                        member: m.member,
                        tick: None,
                        bytes: 0,
                        values: Arc::default(),
                        pending: None,
                    },
                );
                out.send(m.peer, Channel::Bulk, header(READY, m.room, m.member));
            }
            Side::Client(rooms) => {
                rooms.remove(&m.room);
            }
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
        let m = Membership {
            room,
            member,
            peer: from,
            inside: true,
        };
        match (&mut self.0, kind) {
            (Side::Server(s), READY | ACK | PAGE_ACK) => s.receive(now, m, kind, r, out),
            (Side::Client(rooms), PAGE | UPDATE) => {
                // Leave can overtake final messages in either direction.
                let Some(replica) = rooms
                    .get_mut(&room)
                    .filter(|c| c.member == member && c.peer == from)
                else {
                    return Ok(());
                };
                match kind {
                    PAGE if body.len() < PAGE_SIZE => replica.page(r, m, out),
                    UPDATE if body.len() < UPDATE_SIZE => replica.update(r, m, out),
                    _ => Err(Violation),
                }
            }
            _ => Err(Violation),
        }
    }

    fn tick(&mut self, now: Instant, out: &mut Out) -> Option<Instant> {
        let Side::Server(s) = &mut self.0 else {
            return None;
        };
        if s.next? <= now {
            s.publish(now, out);
        }
        s.next
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::{Link, World};

    const ROOM: RoomId = RoomId(7);
    const LONG: Duration = Duration::from_secs(12);

    fn member(id: usize) -> Membership {
        Membership {
            room: ROOM,
            member: MemberId(id as u32),
            peer: PeerId(id as u64),
            inside: true,
        }
    }

    fn join(w: &mut World, id: usize) {
        let Event::Connected { peer, .. } = w.nodes[0].events[id - 1] else {
            panic!()
        };
        w.nodes[0].hub.with(w.now, |_, _, out| {
            out.moved(Membership { peer, ..member(id) })
        });
        let Event::Connected { peer, .. } = w.nodes[id].events[0] else {
            panic!()
        };
        w.nodes[id].hub.with(w.now, |_, _, out| {
            out.moved(Membership { peer, ..member(id) })
        });
    }

    #[test]
    fn one_hundred_members_converge_at_twenty_percent_loss() {
        let mut w = World::new(57, 100, Link::good());
        // Establish sessions in order so we know which server peer is each client.
        for i in 1..=100 {
            w.dial(i);
            assert!(w.run(LONG, |w| w.nodes[0].events.len() == i
                && !w.nodes[i].events.is_empty()));
        }
        w.link = Link::bad(20);
        for i in 1..100 {
            join(&mut w, i);
        }
        w.nodes[0].hub.with(w.now, |p, now, _| {
            p.state.edit(now, ROOM, 5, Some(vec![42])).unwrap()
        });
        assert!(w.run(LONG, |w| {
            w.nodes[1..100].iter().all(|n| n.events.len() >= 2)
        }));
        for i in 0..10 {
            w.nodes[0].hub.with(w.now, |p, now, _| {
                p.state.edit(now, ROOM, i % 3, Some(vec![i as u8])).unwrap();
                p.state.edit(now, ROOM, 5, None).unwrap();
            });
            w.run(PERIOD, |_| false);
        }
        join(&mut w, 100);
        assert!(w.run(LONG, |w| w.nodes[1..].iter().all(|n| matches!(
            n.events.last(),
            Some(Event::State(StateEvent { tick: 12, .. }))
        ))));
        assert!(matches!(
            w.nodes[100].events[1],
            Event::State(StateEvent { resynced: true, .. })
        ));
        let expected = Values::from([(0, vec![9]), (1, vec![7]), (2, vec![8])]);
        for n in &mut w.nodes {
            let view = n.hub.with(w.now, |p, _, _| p.state.view(ROOM)).unwrap();
            assert_eq!(*view, expected);
        }
    }

    fn transfer(now: Instant, to: &mut State, from: &mut Out) -> Out {
        let mut result = Out::default();
        for (peer, channel, msg) in from.sends.drain(..) {
            assert!(
                msg.len()
                    <= if channel == Channel::Bulk {
                        PAGE_SIZE
                    } else {
                        UPDATE_SIZE
                    }
            );
            to.receive(now, peer, msg[0], &msg[1..], &mut result)
                .unwrap();
        }
        result
    }

    fn pair(now: Instant) -> (State, State) {
        let mut server = State::new(Role::Server, &Limits::default());
        let mut client = State::new(Role::Client, &Limits::default());
        let mut out = Out::default();
        server.moved(now, member(1), &mut out);
        client.moved(now, member(1), &mut out);
        transfer(now, &mut server, &mut out);
        server.tick(now + PERIOD, &mut out);
        let mut reply = transfer(now + PERIOD, &mut client, &mut out);
        transfer(now + PERIOD, &mut server, &mut reply);
        (server, client)
    }

    #[test]
    fn lost_ack_repeated_delta_and_reordering() {
        let start = Instant::now();
        let (mut server, mut client) = pair(start);
        let mut now = start + PERIOD;
        let mut out = Out::default();
        server.edit(now, ROOM, 9, Some(vec![])).unwrap();
        now += PERIOD;
        server.tick(now, &mut out);
        let mut lost = transfer(now, &mut client, &mut out);
        assert_eq!(lost.events.len(), 1);
        server.edit(now, ROOM, 9, None).unwrap();
        now += PERIOD;
        server.tick(now, &mut out);
        let mut repeat = transfer(now, &mut client, &mut out);
        assert!(repeat.events.is_empty());
        assert!(client.view(ROOM).unwrap().contains_key(&9));
        transfer(now, &mut server, &mut repeat);
        now += PERIOD;
        server.tick(now, &mut out);
        let mut reply = transfer(now, &mut client, &mut out);
        assert!(client.view(ROOM).unwrap().is_empty());
        transfer(now, &mut server, &mut reply);
        transfer(now, &mut server, &mut lost);
        assert!(server.tick(now + PERIOD, &mut out).is_none());
        assert!(out.sends.is_empty());
    }

    #[test]
    fn paged_snapshot_is_atomic_and_catches_up_after_edits() {
        let start = Instant::now();
        let (mut server, mut client) = pair(start);
        let now = start + PERIOD;
        let mut out = Out::default();
        for i in 0..1024 {
            server.edit(now, ROOM, i, Some(vec![1; MAX_VALUE])).unwrap();
        }
        assert_eq!(
            server.edit(now, ROOM, 1024, Some(vec![1])),
            Err(StateError::Full)
        );
        let now = now + PERIOD;
        server.tick(now, &mut out);
        server.edit(now, ROOM, 1000, None).unwrap();
        let mut pages = 0;
        while !out.sends.is_empty() {
            assert_eq!(out.sends.len(), 1);
            assert_eq!(out.sends[0].1, Channel::Bulk);
            assert!(client.view(ROOM).unwrap().is_empty());
            let mut reply = transfer(now, &mut client, &mut out);
            out = transfer(now, &mut server, &mut reply);
            pages += 1;
        }
        assert!(pages > 1);
        let old = client.view(ROOM).unwrap();
        assert_eq!(old.len(), 1024);
        server.tick(now + PERIOD, &mut out);
        transfer(now + PERIOD, &mut client, &mut out);
        assert_eq!(client.view(ROOM).unwrap(), server.view(ROOM).unwrap());
        assert!(old.contains_key(&1000));
    }

    #[test]
    fn falling_behind_history_requires_a_snapshot_even_for_a_small_change() {
        let start = Instant::now();
        let (mut server, mut client) = pair(start);
        let now = start + PERIOD;
        for i in 0..=HISTORY {
            server.edit(now, ROOM, 3, Some(vec![i as u8])).unwrap();
        }
        let mut out = Out::default();
        server.tick(now + PERIOD, &mut out);
        assert_eq!(out.sends[0].1, Channel::Bulk);
        let reply = transfer(now + PERIOD, &mut client, &mut out);
        assert!(matches!(
            reply.events[0],
            Event::State(StateEvent { resynced: true, .. })
        ));
        assert_eq!(client.view(ROOM).unwrap(), server.view(ROOM).unwrap());
    }

    #[test]
    fn malformed_update_does_not_partially_mutate_a_room() {
        let now = Instant::now();
        let (mut server, mut client) = pair(now);
        let mut out = Out::default();
        let mut msg = header(UPDATE, ROOM, MemberId(1));
        msg.extend(0u64.to_be_bytes());
        msg.extend(2u64.to_be_bytes());
        entry(&mut msg, 1, Some(&vec![42]));
        entry(&mut msg, 2, Some(&vec![43]));
        msg.pop();
        for state in [&mut server, &mut client] {
            assert_eq!(
                state.receive(now, PeerId(1), UPDATE, &msg[1..], &mut out),
                Err(Violation)
            );
            assert!(state.view(ROOM).unwrap().is_empty());
            state.moved(
                now,
                Membership {
                    inside: false,
                    ..member(1)
                },
                &mut out,
            );
            assert_eq!(state.view(ROOM), Err(StateError::NoRoom));
        }
        assert!(out.sends.is_empty());
    }

    #[test]
    fn only_one_snapshot_per_peer_and_leaving_unblocks_the_next() {
        let now = Instant::now();
        let mut server = State::new(Role::Server, &Limits::default());
        let mut client = State::new(Role::Client, &Limits::default());
        let mut out = Out::default();
        let first = member(1);
        let second = Membership {
            room: RoomId(8),
            member: MemberId(2),
            ..first
        };
        for m in [first, second] {
            server.moved(now, m, &mut out);
            client.moved(now, m, &mut out);
        }
        transfer(now, &mut server, &mut out);
        let now = now + PERIOD;
        server.tick(now, &mut out);
        assert_eq!(out.sends.len(), 1);
        let left = Membership {
            inside: false,
            ..first
        };
        server.moved(now, left, &mut out);
        client.moved(now, left, &mut out);
        let rejoin = Membership {
            member: MemberId(3),
            ..first
        };
        client.moved(now, rejoin, &mut Out::default());
        let late = transfer(now, &mut client, &mut out);
        assert!(late.sends.is_empty() && late.events.is_empty());
        assert_eq!(client.view(ROOM), Err(StateError::WaitingForSnapshot));
        server.tick(now + PERIOD, &mut out);
        let reply = transfer(now + PERIOD, &mut client, &mut out);
        assert_eq!(reply.events.len(), 1);
        assert!(client.view(second.room).unwrap().is_empty());
    }

    #[test]
    fn limits_apply_to_the_result_of_a_delta() {
        let mut source = Source::default();
        for i in 1..=MAX_KEYS as u32 {
            source.edit(i, Some(vec![])).unwrap();
        }
        assert_eq!(source.edit(0, Some(vec![])), Err(StateError::Full));
        let base = source.tick;
        let mut replica = Replica {
            peer: PeerId(1),
            member: MemberId(1),
            tick: Some(base),
            bytes: 0,
            values: source.values.clone(),
            pending: None,
        };
        // The insertion sorts before the removal, but the result fits.
        source.edit(2, None).unwrap();
        source.edit(0, Some(vec![])).unwrap();
        let msg = source.delta(ROOM, MemberId(1), base).unwrap();
        replica
            .update(Reader(&msg[7..]), member(1), &mut Out::default())
            .unwrap();
        assert_eq!(replica.values, source.values);
    }
}
