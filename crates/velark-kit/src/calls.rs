//! Client-to-server calls on reliable channel 1. See [`Node::call`] and [`Node::start_call`].
//!
//! ```no_run
//! # use velark_kit::{Node, Event};
//! # async fn serve(server: &mut Node) -> Result<(), Box<dyn std::error::Error>> {
//! while let Ok(event) = server.next().await {
//!     if let Event::Calls(request) = event
//!         && let Some(call) = server.start_call(request).await
//!     {
//!         // This example permits every connected peer to echo bytes.
//!         // Check call.peer() against application policy before doing real work.
//!         if call.method() == 1 {
//!             call.answer(call.body()).await?;
//!         } else {
//!             call.reject(b"unknown method").await?;
//!         }
//!     }
//! }
//! # Ok(())
//! # }
//! ```
//!
//! Each session numbers requests from 1, in order, without wrapping. The server keeps a
//! high-water mark even after it forgets a result. It never reissues an event for an old
//! number. Neither end retries on a new session. Retrying an uncertain operation yourself
//! needs an application-level idempotency key.
//!
//! All integers are big-endian. A request is 0x30, id (4), method (2), remaining milliseconds
//! (4), then the body. An answer is 0x31, id (4), status (1), then the body. Status 0 is
//! success, 1 is application rejection, 2 is expired before starting, 3 is busy and 4 is
//! unknown. Only 0 and 1 carry data. Either body is at most 60,000 bytes. A client limits
//! its requests to the lower of the two [`Limits::calls`] settings. Each server session
//! can hold up to 1 MiB of unclaimed request bodies.
use crate::{
    Event, Node,
    handle::Handle,
    hello::{Agreed, Limits},
    part::{Out, Part, PeerId, Role, Violation},
    wire::{Channel, Reader},
};
use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

const REQUEST: u8 = 0x30;
const ANSWER: u8 = 0x31;
const OK: u8 = 0;
const REJECTED: u8 = 1;
const EXPIRED: u8 = 2;
const BUSY: u8 = 3;
const UNKNOWN: u8 = 4;
const MAX_BODY: usize = 60_000;
const QUEUED_BYTES: usize = 1 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CallError {
    /// No active server session.
    NotConnected,
    /// Request or answer exceeds 60,000 bytes.
    TooLarge,
    /// The timeout must fit in 1 to 2^32 - 1 milliseconds, rounded up.
    InvalidTimeout,
    /// The local or remote in-flight limit was reached. The call did not start.
    Busy,
    /// This session used every request number.
    Exhausted,
    /// The request expired before it could start.
    Expired,
    /// The server application returned these error bytes.
    Rejected(Vec<u8>),
    /// The call may have run. The deadline passed or the session ended without a result.
    Unknown,
}
impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotConnected => "no server session",
            Self::TooLarge => "call body too large",
            Self::InvalidTimeout => "invalid call timeout",
            Self::Busy => "too many calls in flight",
            Self::Exhausted => "no more call numbers in this session",
            Self::Expired => "call expired before starting",
            Self::Rejected(_) => "call rejected",
            Self::Unknown => "call outcome unknown",
        })
    }
}
impl std::error::Error for CallError {}

/// A notification only. The body stays in the bounded queue until claimed or expired.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallEvent {
    peer: PeerId,
    id: u32,
    until: Instant,
    // Distinguishes nodes even when their session and request numbers coincide.
    ticket: Arc<()>,
}
impl CallEvent {
    /// Session that requested the call.
    pub fn peer(&self) -> PeerId {
        self.peer
    }

    /// Whether the server's wait budget has elapsed.
    pub fn expired(&self, now: Instant) -> bool {
        now >= self.until
    }
}

/// One claimed request. May be moved to another task to reply out of order.
pub struct Call {
    handle: Handle,
    request: CallEvent,
    method: u16,
    body: Vec<u8>,
}
impl Call {
    pub fn peer(&self) -> PeerId {
        self.request.peer
    }
    pub fn method(&self) -> u16 {
        self.method
    }
    pub fn body(&self) -> &[u8] {
        &self.body
    }
    /// Queue a success. Only the first answer or rejection can be accepted.
    pub async fn answer(&self, body: &[u8]) -> Result<(), CallError> {
        self.finish(OK, body).await
    }
    /// Queue an application error, for example a refusal to perform this operation.
    pub async fn reject(&self, body: &[u8]) -> Result<(), CallError> {
        self.finish(REJECTED, body).await
    }
    async fn finish(&self, status: u8, body: &[u8]) -> Result<(), CallError> {
        if body.len() > MAX_BODY {
            return Err(CallError::TooLarge);
        }
        let (peer, id, body) = (self.peer(), self.request.id, body.to_vec());
        self.handle
            .with(move |parts, now, out| parts.calls.finish(now, peer, id, status, &body, out))
            .await
            .map_err(|_| CallError::Unknown)?
    }
}

impl Node {
    /// Call a method on this client's server. The deadline includes the local queue wait.
    /// Dropping the future does not undo a request. After dispatch a timeout yields
    /// [`CallError::Unknown`], since the server may already have acted.
    pub async fn call(
        &self,
        method: u16,
        body: &[u8],
        timeout: Duration,
    ) -> Result<Vec<u8>, CallError> {
        if body.len() > MAX_BODY {
            return Err(CallError::TooLarge);
        }
        if timeout.is_zero() || timeout > Duration::from_millis(u32::MAX.into()) {
            return Err(CallError::InvalidTimeout);
        }
        let until = Instant::now() + timeout;
        let body = body.to_vec();
        let (reply, result) = oneshot::channel();
        let wait = async {
            self.handle
                .with(move |parts, now, out| {
                    parts.calls.send(now, method, &body, until, reply, out)
                })
                .await
                .map_err(|_| CallError::Unknown)??;
            result.await.unwrap_or(Err(CallError::Unknown))
        };
        tokio::time::timeout_at(until.into(), wait)
            .await
            .unwrap_or(Err(CallError::Unknown))
    }

    /// Claim a request once, immediately before running it. Returns `None` if it is stale,
    /// belongs to a different node or has already been claimed. The server measures the
    /// transmitted remaining time from receipt, since the hosts have separate clocks.
    pub async fn start_call(&self, request: CallEvent) -> Option<Call> {
        let handle = self.handle.clone();
        self.handle
            .with(move |parts, now, _| {
                let (method, body) = parts.calls.start(now, &request)?;
                Some(Call {
                    handle,
                    request,
                    method,
                    body,
                })
            })
            .await
            .ok()
            .flatten()
    }
}

type Reply = oneshot::Sender<Result<Vec<u8>, CallError>>;

enum Stage {
    Waiting(Reply),
    Queued(Arc<()>, u16, Vec<u8>),
    Running,
}

struct Session {
    limit: usize,
    last: u32,
    queued_bytes: usize,
    active: HashMap<u32, (Instant, Stage)>,
}

pub(crate) struct Calls {
    role: Role,
    limit: usize,
    sessions: HashMap<PeerId, Session>,
    deadlines: BTreeSet<(Instant, PeerId, u32)>,
}

fn answer(out: &mut Out, peer: PeerId, id: u32, status: u8, body: &[u8]) {
    let mut message = vec![ANSWER];
    message.extend(id.to_be_bytes());
    message.push(status);
    message.extend(body);
    out.send(peer, Channel::Calls, message);
}

impl Calls {
    pub fn new(role: Role, limits: &Limits) -> Self {
        Self {
            role,
            limit: limits.calls.into(),
            sessions: HashMap::new(),
            deadlines: BTreeSet::new(),
        }
    }

    fn send(
        &mut self,
        now: Instant,
        method: u16,
        body: &[u8],
        until: Instant,
        reply: Reply,
        out: &mut Out,
    ) -> Result<(), CallError> {
        if self.role != Role::Client || self.sessions.len() != 1 {
            return Err(CallError::NotConnected);
        }
        let (&peer, session) = self.sessions.iter_mut().next().unwrap();
        if now >= until || reply.is_closed() {
            return Err(CallError::Expired);
        }
        if session.active.len() >= session.limit {
            return Err(CallError::Busy);
        }
        let ms = (until - now).as_nanos().div_ceil(1_000_000) as u32;
        let id = session.last.checked_add(1).ok_or(CallError::Exhausted)?;
        session.last = id;
        session.active.insert(id, (until, Stage::Waiting(reply)));
        self.deadlines.insert((until, peer, id));
        let mut message = vec![REQUEST];
        message.extend(id.to_be_bytes());
        message.extend(method.to_be_bytes());
        message.extend(ms.to_be_bytes());
        message.extend(body);
        out.send(peer, Channel::Calls, message);
        Ok(())
    }

    fn start(&mut self, now: Instant, request: &CallEvent) -> Option<(u16, Vec<u8>)> {
        let session = self.sessions.get_mut(&request.peer)?;
        let (_, stage) = session.active.get_mut(&request.id)?;
        let Stage::Queued(ticket, method, body) = stage else {
            return None;
        };
        if request.expired(now) || !Arc::ptr_eq(ticket, &request.ticket) {
            return None;
        }
        session.queued_bytes -= body.len();
        let work = (*method, std::mem::take(body));
        *stage = Stage::Running;
        Some(work)
    }

    fn finish(
        &mut self,
        now: Instant,
        peer: PeerId,
        id: u32,
        status: u8,
        body: &[u8],
        out: &mut Out,
    ) -> Result<(), CallError> {
        let session = self.sessions.get_mut(&peer).ok_or(CallError::Unknown)?;
        let Some(&(until, Stage::Running)) = session.active.get(&id) else {
            return Err(CallError::Unknown);
        };
        if now >= until {
            return Err(CallError::Unknown);
        }
        session.active.remove(&id);
        self.deadlines.remove(&(until, peer, id));
        answer(out, peer, id, status, body);
        Ok(())
    }
}

impl Part for Calls {
    fn came(&mut self, _: Instant, peer: PeerId, agreed: &Agreed, _: &mut Out) {
        let limit = match self.role {
            Role::Client => self.limit.min(agreed.calls.into()),
            Role::Server => self.limit,
        };
        self.sessions.insert(
            peer,
            Session {
                limit,
                last: 0,
                queued_bytes: 0,
                active: HashMap::new(),
            },
        );
    }

    fn receive(
        &mut self,
        now: Instant,
        from: PeerId,
        kind: u8,
        body: &[u8],
        out: &mut Out,
    ) -> Result<(), Violation> {
        let session = self.sessions.get_mut(&from).ok_or(Violation)?;
        let mut r = Reader(body);
        let id = r.u32().filter(|&id| id != 0).ok_or(Violation)?;
        match (self.role, kind) {
            (Role::Server, REQUEST) => {
                let method = r.u16().ok_or(Violation)?;
                let ms = r.u32().ok_or(Violation)?;
                if r.0.len() > MAX_BODY {
                    return Err(Violation);
                }
                if id <= session.last {
                    return Ok(());
                }
                // Channel 1 is reliable and ordered. A gap cannot be packet loss.
                if id != session.last + 1 {
                    return Err(Violation);
                }
                session.last = id;
                if ms == 0 {
                    answer(out, from, id, EXPIRED, &[]);
                } else if session.active.len() >= session.limit
                    || session.queued_bytes + r.0.len() > QUEUED_BYTES
                {
                    // The client's clock may have expired an older request before ours.
                    answer(out, from, id, BUSY, &[]);
                } else {
                    let until = now + Duration::from_millis(ms.into());
                    let ticket = Arc::new(());
                    session.queued_bytes += r.0.len();
                    session.active.insert(
                        id,
                        (until, Stage::Queued(ticket.clone(), method, r.0.to_vec())),
                    );
                    self.deadlines.insert((until, from, id));
                    out.event(Event::Calls(CallEvent {
                        peer: from,
                        id,
                        until,
                        ticket,
                    }));
                }
            }
            (Role::Client, ANSWER) => {
                let status = r.u8().ok_or(Violation)?;
                if id > session.last
                    || r.0.len() > MAX_BODY
                    || status > UNKNOWN
                    || (status > REJECTED && !r.0.is_empty())
                {
                    return Err(Violation);
                }
                // Ignore an answer after expiry, or a repeated answer.
                if let Some((until, Stage::Waiting(reply))) = session.active.remove(&id) {
                    self.deadlines.remove(&(until, from, id));
                    let result = match status {
                        _ if now >= until => Err(CallError::Unknown),
                        OK => Ok(r.0.to_vec()),
                        REJECTED => Err(CallError::Rejected(r.0.to_vec())),
                        EXPIRED => Err(CallError::Expired),
                        BUSY => Err(CallError::Busy),
                        _ => Err(CallError::Unknown),
                    };
                    let _ = reply.send(result);
                }
            }
            _ => return Err(Violation),
        }
        Ok(())
    }

    fn tick(&mut self, now: Instant, out: &mut Out) -> Option<Instant> {
        while let Some(&(until, peer, id)) = self.deadlines.first() {
            if until > now {
                return Some(until);
            }
            self.deadlines.pop_first();
            let session = self.sessions.get_mut(&peer).unwrap();
            let (_, stage) = session.active.remove(&id).unwrap();
            match stage {
                Stage::Waiting(reply) => {
                    let _ = reply.send(Err(CallError::Unknown));
                }
                Stage::Queued(_, _, body) => {
                    session.queued_bytes -= body.len();
                    answer(out, peer, id, EXPIRED, &[]);
                }
                Stage::Running => answer(out, peer, id, UNKNOWN, &[]),
            }
        }
        None
    }

    fn gone(&mut self, _: Instant, peer: PeerId, _: &mut Out) {
        if let Some(session) = self.sessions.remove(&peer) {
            for (id, (until, stage)) in session.active {
                self.deadlines.remove(&(until, peer, id));
                if let Stage::Waiting(reply) = stage {
                    let _ = reply.send(Err(CallError::Unknown));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Identity,
        sim::{Link, World},
    };

    const LONG: Duration = Duration::from_secs(30);
    const PEER: PeerId = PeerId(1);

    fn connected(role: Role, local: u16, remote: u16) -> Calls {
        let mut calls = Calls::new(
            role,
            &Limits {
                calls: local,
                ..Limits::default()
            },
        );
        let agreed = Agreed {
            version: 2,
            features: 0,
            message: 0,
            calls: remote,
        };
        calls.came(Instant::now(), PEER, &agreed, &mut Out::default());
        calls
    }

    fn request(id: u32, ms: u32) -> Vec<u8> {
        let mut body = id.to_be_bytes().to_vec();
        body.extend(7u16.to_be_bytes());
        body.extend(ms.to_be_bytes());
        body.extend(b"hello");
        body
    }

    fn take(events: &mut Vec<Event>) -> CallEvent {
        let Event::Calls(request) = events.pop().unwrap() else {
            panic!("expected a call")
        };
        request
    }

    #[test]
    fn only_unstarted_calls_can_expire_with_a_definite_outcome() {
        let (mut server, mut out) = (connected(Role::Server, 2, 2), Out::default());
        let now = Instant::now();
        for id in 1..=3 {
            server
                .receive(now, PEER, REQUEST, &request(id, 5), &mut out)
                .unwrap();
        }
        assert_eq!(out.sends.pop().unwrap().2, [ANSWER, 0, 0, 0, 3, BUSY]);
        let running = take(&mut out.events);
        let waiting = take(&mut out.events);
        assert!(server.start(now, &running).is_some());
        let deadline = now + Duration::from_millis(5);
        assert_eq!(server.tick(now, &mut out), Some(deadline));
        assert!(server.start(deadline, &waiting).is_none());
        assert_eq!(server.tick(deadline, &mut out), None);
        assert_eq!(out.sends[0].2, [ANSWER, 0, 0, 0, 1, EXPIRED]);
        assert_eq!(out.sends[1].2, [ANSWER, 0, 0, 0, 2, UNKNOWN]);
        assert_eq!(server.sessions[&PEER].queued_bytes, 0);
        assert_eq!(
            server.finish(deadline, PEER, 2, OK, b"", &mut out),
            Err(CallError::Unknown)
        );
        // Even after expiry and removal neither request can start again.
        for id in 1..=2 {
            server
                .receive(deadline, PEER, REQUEST, &request(id, 5), &mut out)
                .unwrap();
        }
        assert!(out.events.is_empty());
    }

    #[test]
    fn sender_obeys_both_limits_and_never_reuses_a_number() {
        let now = Instant::now();
        for (local, remote) in [(1, 5), (5, 1)] {
            let mut calls = connected(Role::Client, local, remote);
            let mut out = Out::default();
            let (reply, mut result) = oneshot::channel();
            calls
                .send(now, 7, b"hello", now + LONG, reply, &mut out)
                .unwrap();
            assert_eq!(&out.sends[0].2[1..], &request(1, 30000));
            let (reply, _other) = oneshot::channel();
            assert_eq!(
                calls.send(now, 8, b"", now + LONG, reply, &mut out),
                Err(CallError::Busy)
            );
            calls.tick(now + LONG, &mut out);
            assert_eq!(result.try_recv().unwrap(), Err(CallError::Unknown));
            calls
                .receive(now + LONG, PEER, ANSWER, &[0, 0, 0, 1, OK], &mut out)
                .unwrap();
            calls.sessions.get_mut(&PEER).unwrap().last = u32::MAX;
            let (reply, _other) = oneshot::channel();
            assert_eq!(
                calls.send(now, 7, b"", now + LONG, reply, &mut out),
                Err(CallError::Exhausted)
            );
            assert_eq!(out.sends.len(), 1);
        }
    }

    #[test]
    fn queued_byte_limit_is_released_on_claim_and_disconnect() {
        let now = Instant::now();
        let (mut server, mut out) = (connected(Role::Server, 64, 64), Out::default());
        let count = (QUEUED_BYTES / MAX_BODY) as u32;
        for id in 1..=count + 1 {
            let mut message = request(id, 100);
            message.resize(MAX_BODY + 10, 0);
            server
                .receive(now, PEER, REQUEST, &message, &mut out)
                .unwrap();
        }
        assert_eq!(out.events.len(), count as usize);
        assert_eq!(out.sends.len(), 1);
        assert_eq!(out.sends[0].2[5], BUSY);
        let ready = take(&mut out.events);
        assert!(server.start(now, &ready).is_some());
        assert_eq!(
            server.sessions[&PEER].queued_bytes,
            (count as usize - 1) * MAX_BODY
        );
        server.gone(now, PEER, &mut out);
        assert!(server.sessions.is_empty());
        assert!(server.deadlines.is_empty());
        assert!(server.start(now, &take(&mut out.events)).is_none());
    }

    #[test]
    fn malformed_messages_never_dispatch() {
        let now = Instant::now();
        let mut server = connected(Role::Server, 1, 1);
        let mut client = connected(Role::Client, 1, 1);
        let mut out = Out::default();
        let mut data = request(1, 1);
        for end in 0..10 {
            assert_eq!(
                server.receive(now, PEER, REQUEST, &data[..end], &mut out),
                Err(Violation)
            );
        }
        data.resize(MAX_BODY + 11, 0);
        for bad in [data, request(0, 3), request(2, 5)] {
            assert_eq!(
                server.receive(now, PEER, REQUEST, &bad, &mut out),
                Err(Violation)
            );
        }
        assert_eq!(
            client.receive(now, PEER, REQUEST, &request(1, 1), &mut out),
            Err(Violation)
        );
        let (reply, mut result) = oneshot::channel();
        client
            .send(now, 1, b"", now + LONG, reply, &mut out)
            .unwrap();
        for bad in [
            vec![0, 0, 0, 1],
            vec![0, 0, 0, 1, 8],
            vec![0, 0, 0, 1, BUSY, 1],
            vec![0, 0, 0, 2, OK],
        ] {
            assert_eq!(
                client.receive(now, PEER, ANSWER, &bad, &mut out),
                Err(Violation)
            );
        }
        assert!(out.events.is_empty());
        assert!(result.try_recv().is_err());
    }

    fn dial(w: &mut World) {
        w.dial(1);
        assert!(w.run(LONG, |w| w.nodes.iter().all(|n| !n.events.is_empty())));
        for n in &mut w.nodes {
            assert!(matches!(n.events.pop(), Some(Event::Connected { .. })));
        }
    }

    fn exchange(w: &mut World) -> (CallEvent, oneshot::Receiver<Result<Vec<u8>, CallError>>) {
        let (reply, result) = oneshot::channel();
        w.nodes[1].hub.with(w.now, |p, now, out| {
            p.calls
                .send(now, 7, b"hello", now + LONG, reply, out)
                .unwrap();
        });
        assert!(w.run(LONG, |w| !w.nodes[0].events.is_empty()));
        let request = take(&mut w.nodes[0].events);
        w.nodes[0].hub.with(w.now, |p, now, _| {
            assert_eq!(p.calls.start(now, &request), Some((7, b"hello".to_vec())));
            assert!(p.calls.start(now, &request).is_none());
        });
        (request, result)
    }

    #[test]
    fn loss_repeats_and_redial_do_not_rerun_a_call() {
        for seed in 1..=6 {
            let mut w = World::new(
                seed,
                1,
                Link {
                    repeat: 80,
                    ..Link::bad(20)
                },
            );
            dial(&mut w);
            let (old, mut first) = exchange(&mut w);
            // The operation ran just before a network outage. No answer made it back.
            w.link.loss = 100;
            assert!(w.run(LONG, |w| w.nodes.iter().all(|n| n.hub.sessions() == 0)));
            assert_eq!(first.try_recv().unwrap(), Err(CallError::Unknown));
            for n in &mut w.nodes {
                assert!(matches!(n.events.pop(), Some(Event::Disconnected { .. })));
                assert!(n.events.is_empty());
            }
            w.link.loss = 20;
            dial(&mut w);
            let (new, mut second) = exchange(&mut w);
            assert_eq!(new.id, old.id);
            assert_ne!(new.peer, old.peer);
            w.nodes[0].hub.with(w.now, |p, now, out| {
                assert_eq!(
                    p.calls.finish(now, old.peer, old.id, OK, b"old", out),
                    Err(CallError::Unknown)
                );
                p.calls
                    .finish(now, new.peer, new.id, OK, b"new", out)
                    .unwrap();
            });
            assert!(w.run(LONG, |_| !second.is_empty()));
            assert_eq!(second.try_recv().unwrap(), Ok(b"new".to_vec()));
            assert!(w.nodes.iter().all(|n| n.events.is_empty()));
        }
    }

    #[tokio::test]
    async fn real_nodes_answer_in_reverse_order() {
        tokio::time::timeout(LONG, async {
            let (s, c) = (Identity::generate().unwrap(), Identity::generate().unwrap());
            let (key, limits) = (s.public(), Limits::default());
            let mut server = Node::listen("127.0.0.1:0".parse().unwrap(), s, [c.public()], limits)
                .await
                .unwrap();
            let client = Node::connect(server.local_addr(), key, c, limits)
                .await
                .unwrap();
            let Event::Connected { peer, .. } = server.next().await.unwrap() else {
                panic!()
            };
            let serve = async {
                let mut work = vec![];
                for _ in 0..2 {
                    let Event::Calls(event) = server.next().await.unwrap() else {
                        panic!()
                    };
                    let call = server.start_call(event.clone()).await.unwrap();
                    assert!(server.start_call(event).await.is_none());
                    assert_eq!(call.peer(), peer);
                    work.push(call);
                }
                for call in work.into_iter().rev() {
                    match call.method() {
                        1 => call.answer(call.body()).await.unwrap(),
                        2 => call.reject(b"denied").await.unwrap(),
                        _ => panic!(),
                    }
                    assert!(call.answer(b"again").await.is_err());
                }
            };
            let ((), one, two) = tokio::join!(
                serve,
                client.call(1, b"ping", LONG),
                client.call(2, b"", LONG)
            );
            assert_eq!(one, Ok(b"ping".to_vec()));
            assert_eq!(two, Err(CallError::Rejected(b"denied".to_vec())));
        })
        .await
        .unwrap();
    }
}
