//! Runs the hub over a socket. One task owns both, and handles talk to it through a bounded
//! queue, so a slow application cannot stall the network.
use crate::{
    event::{Event, Reason},
    handle::{Command, Handle},
    hello::Limits,
    hub::{Action, Hub},
    part::{PeerId, Role},
    rooms::RoomEvent,
    wire::channels,
};
use std::{
    collections::{HashMap, VecDeque},
    io,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};
use tokio::{
    sync::{Notify, mpsc, oneshot},
    task::JoinHandle,
    time::{sleep_until, timeout},
};
use velark_native::{Config, Event as Engine, Identity, PublicKey, SendError, net::AsyncSocket};

/// How long to try to say goodbye.
const FAREWELL: Duration = Duration::from_secs(1);

#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The socket failed, or nobody with the expected key answered.
    Io(io::Error),
    /// The server ended the session before it could be used.
    Refused(Reason),
    /// The application stopped draining reliable events from multiple sessions.
    InboxFull,
    /// The node has stopped.
    Closed,
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => e.fmt(f),
            Self::Refused(reason) => write!(f, "refused: {reason:?}"),
            Self::InboxFull => f.write_str("application inbox is full"),
            Self::Closed => f.write_str("the node has stopped"),
        }
    }
}
impl std::error::Error for Error {}
impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// What the task tells the application.
#[derive(Default)]
struct Inbox {
    state: Mutex<Waiting>,
    changed: Notify,
}
#[derive(Default)]
struct Waiting {
    events: VecDeque<Event>,
    pending: HashMap<PeerId, (usize, usize)>,
    bytes: usize,
    ended: Option<Error>,
}
impl Inbox {
    fn lock(&self) -> MutexGuard<'_, Waiting> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
    fn publish(&self, hub: &mut Hub) -> Result<(), Error> {
        if !hub.has_events() {
            return Ok(());
        }
        let mut waiting = self.lock();
        for event in hub.take_events() {
            if let Some(peer) = waiting.push(event)? {
                hub.slow(peer);
            }
        }
        drop(waiting);
        self.changed.notify_one();
        Ok(())
    }
    fn end(&self, error: Error) {
        self.lock().ended = Some(error);
        self.changed.notify_one();
    }
}
const EVENTS: usize = 8192;
const BYTES: usize = 8 << 20;
const PEER_EVENTS: usize = 256;
const PEER_BYTES: usize = 1 << 20;

fn charge(event: &Event) -> Option<(PeerId, usize)> {
    match event {
        Event::Rooms(RoomEvent::Message { peer, body, .. }) => Some((*peer, body.len())),
        Event::Rooms(RoomEvent::JoinRequest {
            peer, name, ticket, ..
        }) => Some((*peer, name.len() + ticket.len())),
        Event::Calls(request) => Some((request.peer(), 0)),
        _ => None,
    }
}

fn expired(event: &Event, now: Instant) -> bool {
    match event {
        Event::Voice(frame) => now > frame.expires,
        Event::Calls(request) => request.expired(now),
        _ => false,
    }
}

impl Waiting {
    /// Return the session to close if its own messages are crowding out others.
    /// If the whole application falls behind, explicitly end the node instead
    /// of silently dropping a reliable notification.
    fn push(&mut self, event: Event) -> Result<Option<PeerId>, Error> {
        match &event {
            Event::Disconnected { peer, .. }
                if matches!(self.events.back(),
                Some(Event::Connected {peer: p, ..}) if p == peer) =>
            {
                self.events.pop_back();
                return Ok(None);
            }
            Event::Voice(_) if self.events.len() >= EVENTS / 2 => return Ok(None),
            Event::State(update) => {
                if let Some(Event::State(previous)) = self.events.back_mut()
                    && update.room == previous.room
                    && update.member == previous.member
                {
                    previous.tick = update.tick;
                    previous.resynced |= update.resynced;
                    return Ok(None);
                }
            }
            _ => {}
        }
        if let Some((peer, len)) = charge(&event) {
            let (count, bytes) = self.pending.entry(peer).or_default();
            if *count >= PEER_EVENTS || *bytes + len > PEER_BYTES {
                return Ok(Some(peer));
            }
            if self.bytes + len > BYTES {
                return Err(Error::InboxFull);
            }
            *count += 1;
            *bytes += len;
            self.bytes += len;
        }
        if self.events.len() >= EVENTS {
            return Err(Error::InboxFull);
        }
        self.events.push_back(event);
        Ok(None)
    }

    fn pop(&mut self) -> Option<Event> {
        while let Some(event) = self.events.pop_front() {
            if let Some((peer, len)) = charge(&event) {
                let (count, bytes) = self.pending.get_mut(&peer).unwrap();
                *count -= 1;
                *bytes -= len;
                self.bytes -= len;
                if *count == 0 {
                    self.pending.remove(&peer);
                }
            }
            if !expired(&event, Instant::now()) {
                return Some(event);
            }
        }
        None
    }
}

/// A server or a client. Dropping it ends its sessions.
pub struct Node {
    pub(crate) handle: Handle,
    /// Dropped together with the node, which stops the task even if handles are left.
    alive: oneshot::Sender<()>,
    inbox: Arc<Inbox>,
    task: JoinHandle<()>,
    local: SocketAddr,
}
impl Node {
    /// Accept sessions on `local` from the owners of the `allowed` keys.
    pub async fn listen(
        local: SocketAddr,
        identity: Identity,
        allowed: impl IntoIterator<Item = PublicKey>,
        limits: Limits,
    ) -> Result<Self, Error> {
        let mut config = config(identity, &limits);
        config.allowed_peers.extend(allowed);
        let socket = AsyncSocket::listen(local, config).await?;
        Ok(Self::run(Driver::new(
            socket,
            Hub::new(Role::Server, &limits),
        ))?)
    }

    /// Dial the owner of `key` at `server`. Returns once both sides can use the session, so
    /// the first event is its `Connected`.
    pub async fn connect(
        server: SocketAddr,
        key: PublicKey,
        identity: Identity,
        limits: Limits,
    ) -> Result<Self, Error> {
        Self::dial(
            server,
            key,
            identity,
            &limits,
            Hub::new(Role::Client, &limits),
        )
        .await
    }
    async fn dial(
        server: SocketAddr,
        key: PublicKey,
        identity: Identity,
        limits: &Limits,
        mut hub: Hub,
    ) -> Result<Self, Error> {
        let any = match server {
            SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
            SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
        };
        let config = config(identity, limits);
        let (socket, conn) = AsyncSocket::connect(any, server, key, config).await?;
        hub.connected(Instant::now(), conn, key);
        let mut driver = Driver::new(socket, hub);
        loop {
            driver.turn(None).await?;
            if let Some(reason) = driver.last_end {
                return Err(Error::Refused(reason));
            }
            if driver.hub.has_events() {
                // Publish from the driver so later events cannot overtake Connected.
                return Ok(Self::run(driver)?);
            }
        }
    }
    fn run(driver: Driver) -> io::Result<Self> {
        let local = driver.socket.local_addr()?;
        let (handle, requests) = Handle::new();
        let (alive, gone) = oneshot::channel();
        let outside = Outside {
            commands: requests,
            gone,
        };
        let inbox = Arc::new(Inbox::default());
        let task = tokio::spawn(driver.run(outside, inbox.clone()));
        Ok(Self {
            handle,
            alive,
            inbox,
            task,
            local,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    /// Wait for something to happen. Cancelling this loses nothing. After an error the node
    /// is of no use any more.
    pub async fn next(&mut self) -> Result<Event, Error> {
        loop {
            {
                let mut waiting = self.inbox.lock();
                if let Some(event) = waiting.pop() {
                    return Ok(event);
                }
                if let Some(error) = waiting.ended.take() {
                    return Err(error);
                }
            }
            if self.task.is_finished() {
                return Err(Error::Closed);
            }
            tokio::select! {
                () = self.inbox.changed.notified() => {}
                // It has ended, which the next round notices.
                _ = &mut self.task => {}
            }
        }
    }

    /// End the session with a peer and tell it `code`. Does nothing if the peer has left.
    pub async fn disconnect(&self, peer: PeerId, code: u8) -> Result<(), Error> {
        self.handle.ask(move |hub| hub.disconnect(peer, code)).await
    }

    /// End all sessions, tell the peers, and stop. Every `Room` of this node stops working.
    pub async fn close(self) {
        // What was asked for before this still happens.
        let _ = self.handle.ask(|_| ()).await;
        let Self { alive, task, .. } = self;
        drop(alive);
        let _ = task.await;
    }
}

fn config(identity: Identity, limits: &Limits) -> Config {
    let mut config = Config::new(identity, channels());
    config.max_sessions = limits.sessions;
    config.max_sessions_per_peer = limits.sessions_per_key;
    config
}

/// What the task hears from the application.
struct Outside {
    commands: mpsc::Receiver<Command>,
    /// Ends when the node is dropped.
    gone: oneshot::Receiver<()>,
}

struct Driver {
    socket: AsyncSocket,
    hub: Hub,
    /// Why a session ended most recently.
    last_end: Option<Reason>,
}
impl Driver {
    fn new(socket: AsyncSocket, hub: Hub) -> Self {
        Self {
            socket,
            hub,
            last_end: None,
        }
    }

    async fn run(mut self, mut outside: Outside, inbox: Arc<Inbox>) {
        loop {
            match self.turn(Some(&mut outside)).await {
                Ok(true) => {
                    if let Err(e) = inbox.publish(&mut self.hub) {
                        return inbox.end(e);
                    }
                }
                Ok(false) => break,
                Err(e) => return inbox.end(e.into()),
            }
        }
        // The application has let go of the node.
        self.hub.disconnect_all();
        let _ = timeout(FAREWELL, async {
            while self.hub.sessions() > 0 && self.turn(None).await.is_ok() {
                self.hub.take_events();
            }
        })
        .await;
        inbox.end(Error::Closed);
    }

    /// Do what is due, then wait for one thing to happen. Returns false once the
    /// node is gone.
    async fn turn(&mut self, outside: Option<&mut Outside>) -> io::Result<bool> {
        let wake = self.hub.tick(Instant::now());
        self.act().await?;
        // Timed playout must reach the application even if this was the
        // last packet and there is no other work to wake the socket.
        if self.hub.has_events() {
            return Ok(true);
        }
        let Self {
            socket,
            hub,
            last_end,
        } = self;
        let command = async {
            match outside {
                Some(o) => tokio::select! {
                    command = o.commands.recv() => command,
                    _ = &mut o.gone => None,
                },
                None => std::future::pending().await,
            }
        };
        let alarm = async {
            match wake {
                Some(at) => sleep_until(at.into()).await,
                None => std::future::pending().await,
            }
        };
        let mut asked = None;
        tokio::select! {
            result = socket.recv(|event| {
                let now = Instant::now();
                match event {
                    Engine::Connected { conn, peer } => hub.connected(now, conn, peer),
                    Engine::Message { conn, channel, payload } => {
                        hub.message(now, conn, channel, payload);
                    }
                    Engine::Closed { conn, reason } => {
                        *last_end = Some(hub.closed(now, conn, reason));
                    }
                }
            }) => result?,
            command = command => match command {
                Some(command) => asked = Some(command),
                None => return Ok(false),
            },
            () = alarm => {}
        }
        if let Some(command) = asked {
            command(&mut self.hub);
        }
        self.act().await?;
        Ok(true)
    }

    async fn act(&mut self) -> io::Result<()> {
        while let Some(action) = self.hub.action() {
            match action {
                Action::Send(conn, channel, message) => {
                    let Err(e) = self.socket.send(conn, channel as u8, &message).await else {
                        continue;
                    };
                    let inner = e.get_ref().and_then(|e| e.downcast_ref::<SendError>());
                    match inner.copied() {
                        Some(error) => self.hub.refused(conn, error),
                        None => return Err(e),
                    }
                }
                Action::Close(conn, code) => self.socket.close(conn, code).await?,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[track_caller]
    fn soon<T>(f: impl Future<Output = T>) -> impl Future<Output = T> {
        let at = std::panic::Location::caller();
        async move {
            let result = timeout(Duration::from_secs(20), f).await;
            result.unwrap_or_else(|_| panic!("stuck at {at}"))
        }
    }
    async fn pair() -> (Node, Node, PublicKey) {
        let (s, c) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let (server_key, client_key) = (s.public(), c.public());
        let limits = Limits::default();
        let local = "127.0.0.1:0".parse().unwrap();
        let server = Node::listen(local, s, [client_key], limits).await.unwrap();
        let client = Node::connect(server.local_addr(), server_key, c, limits);
        (server, soon(client).await.unwrap(), client_key)
    }

    #[tokio::test]
    async fn two_nodes_meet_and_part() {
        let (mut server, mut client, key) = pair().await;
        let Event::Connected { peer, key: seen } = soon(server.next()).await.unwrap() else {
            panic!("not connected");
        };
        assert_eq!(seen, key);
        let Event::Connected { peer: host, .. } = soon(client.next()).await.unwrap() else {
            panic!("not connected");
        };
        server.disconnect(peer, 42).await.unwrap();
        assert_eq!(
            soon(client.next()).await.unwrap(),
            Event::Disconnected {
                peer: host,
                reason: Reason::Remote(42)
            }
        );
        assert_eq!(
            soon(server.next()).await.unwrap(),
            Event::Disconnected {
                peer,
                reason: Reason::Local
            }
        );
        // A peer that is gone stays gone.
        server.disconnect(peer, 1).await.unwrap();
        soon(client.close()).await;
        soon(server.close()).await;
    }

    #[tokio::test]
    async fn dropping_a_node_says_goodbye() {
        let (mut server, client, _) = pair().await;
        assert!(matches!(
            soon(server.next()).await.unwrap(),
            Event::Connected { .. }
        ));
        drop(client);
        let Event::Disconnected { reason, .. } = soon(server.next()).await.unwrap() else {
            panic!("still connected");
        };
        assert_eq!(reason, Reason::Remote(0));
    }

    #[tokio::test]
    async fn a_forgotten_handle_does_not_keep_a_node_alive() {
        let (mut server, client, _) = pair().await;
        let handle = client.handle.clone();
        assert_eq!(handle.ask(|hub| hub.sessions()).await.unwrap(), 1);
        soon(client.close()).await;
        assert!(matches!(handle.ask(|_| ()).await, Err(Error::Closed)));
        let _ = soon(server.next()).await;
        let handle = server.handle.clone();
        drop(server);
        soon(async { while handle.ask(|_| ()).await.is_ok() {} }).await;
    }

    #[tokio::test]
    async fn a_client_from_another_time_is_refused() {
        let (s, c) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let (key, limits) = (s.public(), Limits::default());
        let local = "127.0.0.1:0".parse().unwrap();
        let server = Node::listen(local, s, [c.public()], limits).await.unwrap();
        let mut hub = Hub::new(Role::Client, &limits);
        hub.speak(0);
        let addr = server.local_addr();
        let refused = soon(Node::dial(addr, key, c, &limits, hub)).await;
        assert!(matches!(refused, Err(Error::Refused(Reason::Version))));
    }

    #[tokio::test]
    async fn a_node_that_stopped_says_so_every_time() {
        let (mut server, mut client, _) = pair().await;
        for node in [&mut server, &mut client] {
            assert!(soon(node.next()).await.is_ok());
            // As if its task had died.
            node.task.abort();
            for _ in 0..3 {
                assert!(matches!(soon(node.next()).await, Err(Error::Closed)));
            }
        }
    }

    #[test]
    fn peers_that_come_and_go_unseen_take_no_memory() {
        let mut waiting = Waiting::default();
        for i in 0..1000 {
            let peer = PeerId(i);
            waiting
                .push(Event::Connected { peer, key: [0; 32] })
                .unwrap();
            let reason = Reason::Lost;
            waiting.push(Event::Disconnected { peer, reason }).unwrap();
        }
        assert!(waiting.events.is_empty());
        let (peer, reason) = (PeerId(1), Reason::Lost);
        waiting.push(Event::Disconnected { peer, reason }).unwrap();
        assert_eq!(waiting.events.len(), 1);
    }

    #[test]
    fn a_backlogged_session_cannot_spend_another_peers_allowance() {
        let mut w = Waiting::default();
        let msg = |peer| {
            Event::Rooms(RoomEvent::Message {
                peer: PeerId(peer),
                room: crate::RoomId(1),
                from: crate::MemberId(2),
                body: vec![0; 64_000],
            })
        };
        for _ in 0..16 {
            assert_eq!(w.push(msg(1)).unwrap(), None);
        }
        assert_eq!(w.push(msg(1)).unwrap(), Some(PeerId(1)));
        assert_eq!(w.push(msg(2)).unwrap(), None);
        w.pop().unwrap();
        assert_eq!(w.push(msg(1)).unwrap(), None);
        while w.pop().is_some() {}
        assert!(w.pending.is_empty());
        assert_eq!(w.bytes, 0);
    }

    #[test]
    fn expired_audio_is_skipped_even_after_delivery_to_the_inbox() {
        let mut w = Waiting::default();
        let frame = crate::streams::VoiceFrame {
            room: crate::RoomId(1),
            from: crate::MemberId(1),
            stream: 1,
            number: 1,
            captured_us: 42,
            body: vec![1],
            expires: Instant::now() - Duration::from_millis(1),
        };
        w.push(Event::Voice(frame)).unwrap();
        assert!(w.pop().is_none());
    }
}
