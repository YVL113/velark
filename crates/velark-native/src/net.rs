//! UDP drivers for [`Endpoint`]. Neither spawns tasks or threads: protocol
//! timers advance only while the application is polling, so poll continuously.
//!
//! A datagram the kernel refuses to take is treated like one lost in transit.
use crate::{
    CloseReason, Config, ConnId, Endpoint, Event, MAX_DATAGRAM, PublicKey, ResumeToken, SendError,
    Sent,
    time::{Clock, Duration, Instant},
};
use std::{
    io::{self, ErrorKind},
    net::{IpAddr, SocketAddr, UdpSocket},
    time,
};
use velark_sys::{FineTimer, wait_readable};

fn invalid(e: impl std::error::Error + Send + Sync + 'static) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, e)
}
fn refused(reason: CloseReason) -> io::Error {
    io::Error::new(
        ErrorKind::ConnectionRefused,
        format!("handshake failed: {reason:?}"),
    )
}

/// Bytes to ask for as the kernel's receive buffer, which may grant less. It covers
/// a full congestion window while this thread is busy or not scheduled. The usual
/// default holds about a hundred datagrams, and the rest of a burst would be lost.
/// The kernel only takes the memory while datagrams wait.
const RECEIVE_BUFFER: usize = 1 << 21;

fn bind(local: SocketAddr) -> io::Result<UdpSocket> {
    let socket = velark_sys::udp::bind(local)?;
    // Only throughput depends on it.
    let _ = velark_sys::udp::set_receive_buffer(&socket, RECEIVE_BUFFER);
    Ok(socket)
}

/// After a silence of this and two round trips, a client asks the system whether it would
/// now send from another address, and asks again as often while the silence lasts.
const LOOK_AGAIN: Duration = Duration::from_millis(100);
/// How long a session tries another socket before it goes back, and how often it looks.
#[cfg(feature = "tokio")]
const TRIAL: Duration = Duration::from_secs(2);
#[cfg(feature = "tokio")]
const TRIAL_STEP: Duration = Duration::from_millis(5);
/// How often a client asks the same while all is well, for a better network may have come
/// back. Twice as long after each such move, so that it cannot go to and fro for ever.
const CONTENT: Duration = Duration::from_secs(5);
/// Longest time between two such questions.
const MOST_CONTENT: Duration = Duration::from_secs(80);
/// Default silence before a client tries another socket.
const REBIND_AFTER: Duration = Duration::from_secs(1);
/// Below this, ordinary jitter would look like a lost network.
const MIN_REBIND: Duration = Duration::from_millis(100);
/// Longest wait between tries, as a multiple of the first.
const REBIND_BACKOFF: u32 = 8;

/// Decides when a client should abandon its socket, because a socket stays tied
/// to the network that was active when it was connected.
struct Rebind {
    after: Option<Duration>,
    last: Option<Instant>,
    factor: u32,
    /// Routers let just this socket through, so silence alone is no reason to leave it.
    keep: bool,
}
impl Rebind {
    fn new(local: SocketAddr) -> Self {
        Self {
            // A fixed port was chosen for a reason, so do not abandon it unasked.
            after: (local.port() == 0).then_some(REBIND_AFTER),
            last: None,
            factor: 1,
            keep: false,
        }
    }
    /// When to rebind if silence lasts since `since`.
    fn due(&mut self, since: Instant) -> Instant {
        let Some(after) = self.after.filter(|_| !self.keep) else {
            return Instant::FAR;
        };
        if self.last.is_some_and(|t| t < since) {
            // Something arrived after the last rebind, so that one worked.
            self.last = None;
            self.factor = 1;
        }
        self.last.unwrap_or(since) + after * self.factor
    }
    fn done(&mut self, now: Instant) {
        if self.last.replace(now).is_some() {
            self.factor = (self.factor * 2).min(REBIND_BACKOFF);
        }
    }
}

/// A token from an earlier session, and a channel and message to send at once.
type First<'a> = (Option<ResumeToken>, Option<(u8, &'a [u8])>);

/// Buffers and state shared by both drivers.
struct Core {
    /// Protocol timers run for a few milliseconds. On the usual Windows tick of 15.6 ms,
    /// acknowledgements leave so late that the sender takes delivered packets for lost.
    _timer: FineTimer,
    endpoint: Endpoint,
    clock: Clock,
    /// The time, if it was read just before returning to the application.
    recent: Option<Instant>,
    /// Set when the UDP socket is connected, which saves a route lookup per send.
    remote: Option<SocketAddr>,
    /// From where the connected socket sends.
    source: Option<IpAddr>,
    /// The dialed session.
    session: Option<ConnId>,
    local: SocketAddr,
    rebind: Rebind,
    /// When the system was last asked for another address.
    looked: Option<Instant>,
    /// How long to wait before asking again while all is well.
    content: Duration,
    /// When to look whether silence has lasted too long. Only worked out once a
    /// wait has ended with nothing, which happens well before that time.
    rebind_by: Instant,
    /// When to see whether the peer has come to another socket too, see `AsyncSocket::switch`.
    trial_at: Option<Instant>,
    /// One byte larger than any valid datagram so oversize input is noticed.
    rx: Box<[u8; MAX_DATAGRAM + 1]>,
    tx: Box<[u8; MAX_DATAGRAM]>,
}
impl Core {
    fn new(config: Config, local: SocketAddr) -> io::Result<Self> {
        let endpoint = Endpoint::new(time::Instant::now(), config).map_err(invalid)?;
        Ok(Self {
            _timer: FineTimer::request(),
            clock: endpoint.clock(),
            endpoint,
            recent: None,
            remote: None,
            source: None,
            session: None,
            local,
            rebind: Rebind::new(local),
            looked: None,
            content: CONTENT,
            rebind_by: Instant::FAR,
            trial_at: None,
            rx: Box::new([0; MAX_DATAGRAM + 1]),
            tx: Box::new([0; MAX_DATAGRAM]),
        })
    }
    fn dial(&mut self, peer: PublicKey, first: Option<First<'_>>) -> io::Result<ConnId> {
        let addr = self.remote.ok_or(ErrorKind::NotConnected)?;
        let now = time::Instant::now();
        let id = match first {
            None => self
                .endpoint
                .connect(now, addr, peer)
                .ok_or_else(|| io::Error::other("cannot start handshake"))?,
            Some((token, early)) => self
                .endpoint
                .connect_early(now, addr, peer, token, early)
                .map_err(send_error)?,
        };
        self.session = Some(id);
        Ok(id)
    }
    fn set_auto_rebind(&mut self, after: Option<time::Duration>) {
        self.rebind.after = after.map(|a| Duration::from(a).max(MIN_REBIND));
        self.rebind_by = self.rebind_at();
    }
    /// Since when the server has owed a reply, if that can mean a lost network.
    fn silent_since(&self) -> Option<(ConnId, Instant)> {
        // A server that has sent no data may still wait for our first packet, and takes it
        // from the address of the handshake only.
        let heard = |id: &ConnId| {
            let stats = self.endpoint.stats(*id);
            stats.is_some_and(|s| s.packets_received > 0)
        };
        let id = self.session.filter(heard)?;
        Some((id, self.endpoint.unanswered_at(id)?))
    }
    /// When to try another socket, or to look whether that is called for.
    fn rebind_at(&mut self) -> Instant {
        if let Some(at) = self.trial_at {
            return at;
        }
        let Some((id, since)) = self.silent_since().filter(|_| self.rebind.after.is_some()) else {
            return Instant::FAR;
        };
        let rtt = self.endpoint.stats(id).and_then(|s| s.smoothed_rtt);
        let patience = LOOK_AGAIN + Duration::from(rtt.unwrap_or_default()) * 2;
        let again = self.looked.map_or(since, |t| t + LOOK_AGAIN);
        self.rebind.due(since).min(again.max(since + patience))
    }
    /// Whether the system would send from another address now. A connected socket keeps its
    /// own, even if the network that it belongs to is gone.
    fn moved(&self) -> bool {
        let now = || {
            let probe = velark_sys::udp::bind(self.elsewhere())?;
            probe.connect(self.remote.ok_or(ErrorKind::NotConnected)?)?;
            probe.local_addr()
        };
        // Without any network there is none.
        source(now()).is_some_and(|ip| self.source != Some(ip))
    }
    /// Where to rebind unasked. The old socket still holds its port.
    fn elsewhere(&self) -> SocketAddr {
        SocketAddr::new(self.local.ip(), 0)
    }
    fn rebound(&mut self) -> Instant {
        let now = time::Instant::now();
        if let Some(id) = self.session {
            self.endpoint.path_changed(now, id);
        }
        self.clock.read(now)
    }
    /// The time at the start of a wait. An application that waits right after
    /// sending gets the time of that call: one clock read less in every exchange.
    /// If it did something else in between, timers run late by that much at most.
    fn start(&mut self) -> Instant {
        self.recent.take().unwrap_or_else(|| self.clock.now())
    }
    /// Run expired timers. Returns true if the client should try another socket.
    fn timers(&mut self, now: Instant, sink: impl FnMut(Event<'_>)) -> bool {
        self.endpoint.on_timeout_at(now, sink);
        self.rebind_by = self.rebind_at();
        if self.rebind_by > now {
            return self.prefers(now);
        }
        if self.trial_at.is_some() {
            return false;
        }
        self.looked = Some(now);
        let silence = self.silent_since();
        let long = silence.is_some_and(|(_, since)| self.rebind.due(since) <= now);
        let elsewhere = long || self.moved();
        if elsewhere {
            self.rebind.done(now);
        }
        self.rebind_by = self.rebind_at();
        elsewhere
    }
    /// Whether the system would now rather use another network than this one that works.
    /// Only asked when a timer runs anyway, so a device that sleeps is not woken for it.
    fn prefers(&mut self, now: Instant) -> bool {
        let heard = self.session.and_then(|id| self.endpoint.stats(id));
        let heard = heard.is_some_and(|s| s.packets_received > 0);
        if !heard || self.rebind.after.is_none() || self.rebind.keep {
            return false;
        }
        if now < *self.looked.get_or_insert(now) + self.content {
            return false;
        }
        self.looked = Some(now);
        let better = self.moved();
        if better {
            self.content = (self.content * 2).min(MOST_CONTENT);
        }
        better
    }
    /// The next time anything needs attention.
    fn deadline(&self) -> Instant {
        self.endpoint.next_timeout_at().min(self.rebind_by)
    }
    /// Nothing to do but wait for the network.
    fn at_rest(&self, now: Instant) -> bool {
        self.endpoint.at_rest(now) && self.rebind_by > now
    }
}

fn source(local: io::Result<SocketAddr>) -> Option<IpAddr> {
    local.ok().map(|at| at.ip())
}

fn transmit(socket: &UdpSocket, data: &[u8], to: SocketAddr, connected: bool) {
    // Some systems refuse an address on a connected socket.
    lossy(match connected {
        true => socket.send(data),
        false => socket.send_to(data, to),
    });
}

/// Whether to wait for a datagram before reading it. A read timeout loses some on Windows.
const WAITS_FIRST: bool = cfg!(windows);
fn bind_std(local: SocketAddr, nonblocking: bool) -> io::Result<UdpSocket> {
    let socket = bind(local)?;
    socket.set_nonblocking(nonblocking)?;
    Ok(socket)
}

/// Blocking driver over a standard UDP socket.
pub struct Socket {
    core: Core,
    socket: UdpSocket,
    busy: bool,
    /// Whether reading from `socket` waits for a datagram.
    blocks: bool,
    /// Milliseconds, zero when not set yet.
    timeout: u64,
}
impl Socket {
    /// Accept sessions on `local`. A socket on `[::]` takes IPv4 as well.
    pub fn listen(local: SocketAddr, config: Config) -> io::Result<Self> {
        Ok(Self {
            core: Core::new(config, local)?,
            socket: bind_std(local, WAITS_FIRST)?,
            busy: false,
            blocks: !WAITS_FIRST,
            timeout: 0,
        })
    }
    /// Bind `local` and establish a session with the holder of `peer` at `remote`.
    pub fn connect(
        local: SocketAddr,
        remote: SocketAddr,
        peer: PublicKey,
        config: Config,
    ) -> io::Result<(Self, ConnId)> {
        Self::open(local, remote, peer, config, None)
    }
    /// The same with fewer round trips, see [`Endpoint::connect_early`].
    pub fn connect_early(
        local: SocketAddr,
        remote: SocketAddr,
        peer: PublicKey,
        config: Config,
        token: Option<ResumeToken>,
        early: Option<(u8, &[u8])>,
    ) -> io::Result<(Self, ConnId)> {
        Self::open(local, remote, peer, config, Some((token, early)))
    }
    fn open(
        local: SocketAddr,
        remote: SocketAddr,
        peer: PublicKey,
        config: Config,
        first: Option<First<'_>>,
    ) -> io::Result<(Self, ConnId)> {
        let (mut this, id) = Self::begin(local, remote, peer, config, first)?;
        let mut outcome = None;
        while outcome.is_none() {
            this.poll(time::Duration::from_secs(1), |e| match e {
                Event::Connected { .. } => outcome = Some(Ok(id)),
                Event::Closed { reason, .. } => outcome = Some(Err(refused(reason))),
                Event::Message { .. } => {}
            })?;
        }
        outcome.unwrap_or_else(|| Err(ErrorKind::TimedOut.into()))?;
        Ok((this, id))
    }
    /// Like [`Socket::connect`], but return at once instead of waiting for the server.
    /// [`Event::Connected`] or [`Event::Closed`] tells how it went. For loops that must not
    /// stand still, together with [`Socket::poll_ready`].
    pub fn dial(
        local: SocketAddr,
        remote: SocketAddr,
        peer: PublicKey,
        config: Config,
    ) -> io::Result<(Self, ConnId)> {
        Self::begin(local, remote, peer, config, None)
    }
    /// The same with fewer round trips, see [`Endpoint::connect_early`].
    pub fn dial_early(
        local: SocketAddr,
        remote: SocketAddr,
        peer: PublicKey,
        config: Config,
        token: Option<ResumeToken>,
        early: Option<(u8, &[u8])>,
    ) -> io::Result<(Self, ConnId)> {
        Self::begin(local, remote, peer, config, Some((token, early)))
    }
    fn begin(
        local: SocketAddr,
        remote: SocketAddr,
        peer: PublicKey,
        config: Config,
        first: Option<First<'_>>,
    ) -> io::Result<(Self, ConnId)> {
        let mut this = Self::listen(local, config)?;
        this.socket.connect(remote)?;
        this.core.remote = Some(remote);
        this.core.source = source(this.socket.local_addr());
        let id = this.core.dial(peer, first)?;
        this.flush(this.core.clock.now());
        Ok((this, id))
    }
    /// The address that the socket is bound to.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }
    /// The protocol behind the socket, for its settings, keys and counters.
    pub fn endpoint(&mut self) -> &mut Endpoint {
        &mut self.core.endpoint
    }
    /// Spin instead of sleeping: [`Socket::poll`] then returns at once when idle.
    /// Lowest latency, at the cost of a full CPU core.
    pub fn set_busy_poll(&mut self, busy: bool) -> io::Result<()> {
        self.set_blocking(!busy && !WAITS_FIRST)?;
        self.busy = busy;
        Ok(())
    }
    fn set_blocking(&mut self, blocks: bool) -> io::Result<()> {
        if self.blocks != blocks {
            self.socket.set_nonblocking(!blocks)?;
            self.blocks = blocks;
        }
        Ok(())
    }

    /// Move a dialed session to a new socket bound to `local`, for example
    /// after the device changed networks. The server follows after one round
    /// trip and unacknowledged reliable data is sent again. Use
    /// `0.0.0.0:0` or `[::]:0` to let the system choose. On error the old
    /// socket stays in use.
    pub fn rebind(&mut self, local: SocketAddr) -> io::Result<()> {
        let remote = self.core.remote.ok_or(ErrorKind::NotConnected)?;
        let socket = bind_std(local, !self.blocks)?;
        socket.connect(remote)?;
        self.socket = socket;
        self.core.local = local;
        self.core.source = source(self.socket.local_addr());
        self.timeout = 0;
        let now = self.core.rebound();
        self.flush(now);
        Ok(())
    }
    /// The system has told the application that the network changed. Moves a dialed session to a
    /// new socket if it would now send from another address, without waiting for a silence, and
    /// returns whether it did. Costs two system calls and sends nothing if all is as before. Does
    /// nothing for a server.
    pub fn network_changed(&mut self) -> io::Result<bool> {
        let moved = self.core.session.is_some() && self.core.moved();
        if moved {
            self.rebind(self.core.elsewhere())?;
        }
        Ok(moved)
    }
    /// Rebind by itself once the server has been silent for this long while
    /// owing a reply, then with backoff. It keeps the local IP and takes any port.
    /// Much sooner if the system would now send from another address, as on a phone that has
    /// left its Wi-Fi, and without any silence some time after a better network came back.
    /// `None` disables all of it. Clients that bind port 0 start with one second, others with
    /// `None`.
    pub fn set_auto_rebind(&mut self, after: Option<time::Duration>) {
        self.core.set_auto_rebind(after);
    }
    /// Run whatever is due at `now`.
    #[cold]
    fn attend(&mut self, now: Instant, sink: impl FnMut(Event<'_>)) {
        if self.core.timers(now, sink) {
            // Without any network this fails, and the next try comes later.
            let _ = self.rebind(self.core.elsewhere());
        }
        self.flush(now);
    }

    fn transmit(&self, n: usize, to: SocketAddr) {
        let connected = self.core.remote.is_some();
        transmit(&self.socket, &self.core.tx[..n], to, connected);
    }
    fn flush(&mut self, now: Instant) {
        while let Some((n, to)) = self.core.endpoint.poll_transmit_at(now, &mut self.core.tx) {
            self.transmit(n, to);
        }
    }

    /// Send a message now if congestion control allows, else queue it.
    pub fn send(&mut self, id: ConnId, channel: u8, payload: &[u8]) -> io::Result<()> {
        let now = self.core.clock.now();
        self.core.recent = Some(now);
        let (socket, connected) = (&self.socket, self.core.remote.is_some());
        let tx = &mut self.core.tx;
        let (sent, _) = self
            .core
            .endpoint
            .send_at(now, id, channel, payload, false, tx, |data, to| {
                transmit(socket, data, to, connected)
            })
            .map_err(send_error)?;
        if sent == Sent::Queued {
            self.flush(now);
        }
        Ok(())
    }

    /// End a session and tell the peer.
    pub fn close(&mut self, id: ConnId, code: u16) -> io::Result<()> {
        self.core.endpoint.close(id, code);
        self.flush(self.core.clock.now());
        Ok(())
    }

    /// Wait up to `wait` for one datagram or timer and hand its events to `sink`.
    pub fn poll(
        &mut self,
        wait: time::Duration,
        mut sink: impl FnMut(Event<'_>),
    ) -> io::Result<()> {
        let now = self.core.start();
        if !self.core.at_rest(now) {
            let mut told = false;
            self.attend(now, |e| {
                told = true;
                sink(e);
            });
            if told {
                // The caller may be waiting for just this, and nothing else may ever come.
                return Ok(());
            }
        }
        if !self.busy {
            let until = self.core.deadline().saturating_duration_since(now);
            let until = until.min(wait.into());
            if WAITS_FIRST {
                wait_readable(&self.socket, until.into())?;
            } else {
                self.set_blocking(true)?;
                self.set_timeout(until)?;
            }
        }
        self.take(sink).map(drop)
    }

    /// Take one datagram if one is there, and run the timers if not, without ever waiting.
    /// True if there was one, so call this until it says false. For loops with a rhythm of
    /// their own, such as the frames of a game. Between the calls no timer runs and no answer
    /// leaves, so call it often: at 60 frames a second everything takes up to 17 ms longer.
    pub fn poll_ready(&mut self, mut sink: impl FnMut(Event<'_>)) -> io::Result<bool> {
        self.set_blocking(false)?;
        let now = self.core.start();
        if !self.core.at_rest(now) {
            // Also while datagrams never stop coming.
            self.attend(now, &mut sink);
        }
        self.take(sink)
    }
    /// Read a datagram and handle it, or else run the timers.
    fn take(&mut self, sink: impl FnMut(Event<'_>)) -> io::Result<bool> {
        let (n, from) = match self.receive() {
            Ok(got) => got,
            Err(e) if is_quiet(&e) => {
                self.attend(self.core.clock.now(), sink);
                return Ok(!is_empty(&e));
            }
            Err(e) => return Err(e),
        };
        let c = &mut self.core;
        let now = c.clock.now();
        if let Some(n) = c
            .endpoint
            .receive_at(now, from, &mut c.rx[..n], &mut c.tx, sink)
        {
            self.transmit(n, from);
        }
        self.flush(now);
        Ok(true)
    }
    fn receive(&mut self) -> io::Result<(usize, SocketAddr)> {
        let rx = &mut self.core.rx[..];
        match self.core.remote {
            Some(from) => Ok((self.socket.recv(rx)?, from)),
            None => self.socket.recv_from(rx),
        }
    }
    /// Round down to a power of two milliseconds so the timeout rarely changes.
    /// Waking early is harmless, and each change costs a system call.
    fn set_timeout(&mut self, until: Duration) -> io::Result<()> {
        let ms = (until.as_micros() / 1000).clamp(1, 1 << 16);
        let wanted = 1 << ms.ilog2();
        if wanted < self.timeout || wanted >= self.timeout * 4 {
            self.timeout = wanted;
            self.socket
                .set_read_timeout(Some(time::Duration::from_millis(wanted)))?;
        }
        Ok(())
    }
}

fn send_error(e: SendError) -> io::Error {
    let kind = match e {
        SendError::NotConnected => ErrorKind::NotConnected,
        SendError::Full => ErrorKind::WouldBlock,
        SendError::UnknownChannel | SendError::TooLarge => ErrorKind::InvalidInput,
    };
    io::Error::new(kind, e)
}
/// A failed send counts as packet loss, whatever the error. Its destination may be
/// a spoofed source address the kernel refuses, which must not stop a server.
fn lossy(_: io::Result<usize>) {}
/// Whether nothing waits after this [quiet](is_quiet) error. Others, like a datagram that is too
/// large or the news that a peer is gone, took their place in the queue, and more may wait.
fn is_empty(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::WouldBlock
            | ErrorKind::TimedOut
            | ErrorKind::Interrupted
            | ErrorKind::HostUnreachable
            | ErrorKind::NetworkUnreachable
            | ErrorKind::NetworkDown
    )
}
/// Errors that a stranger can cause must not stop a driver. ICMP errors are
/// unauthenticated hints, and Windows reports a datagram longer than the buffer as an
/// error where other systems cut it short.
fn is_quiet(e: &io::Error) -> bool {
    const WSAEMSGSIZE: i32 = 10040;
    const WSAENETRESET: i32 = 10052;
    if cfg!(windows) && matches!(e.raw_os_error(), Some(WSAEMSGSIZE | WSAENETRESET)) {
        return true;
    }
    // Linux hands ICMP errors to connected sockets. EACCES, ENONET, EPROTO, EMSGSIZE,
    // ENOPROTOOPT and EHOSTDOWN have no portable kind of their own. EMSGSIZE is the answer
    // of a router to a probe for larger datagrams.
    const ICMP: [i32; 6] = [13, 64, 71, 90, 92, 112];
    if cfg!(any(target_os = "linux", target_os = "android"))
        && e.raw_os_error().is_some_and(|code| ICMP.contains(&code))
    {
        return true;
    }
    // The same on systems with a BSD heritage: EMSGSIZE, ENOPROTOOPT and EHOSTDOWN.
    const BSD: [i32; 3] = [40, 42, 64];
    if cfg!(any(target_vendor = "apple", target_os = "freebsd"))
        && e.raw_os_error().is_some_and(|code| BSD.contains(&code))
    {
        return true;
    }
    matches!(
        e.kind(),
        ErrorKind::WouldBlock
            | ErrorKind::TimedOut
            | ErrorKind::Interrupted
            | ErrorKind::ConnectionRefused
            | ErrorKind::ConnectionReset
            | ErrorKind::HostUnreachable
            | ErrorKind::NetworkUnreachable
            | ErrorKind::NetworkDown
    )
}

#[cfg(feature = "tokio")]
pub use self::with_tokio::{AsyncSocket, Wait};

#[cfg(feature = "tokio")]
mod with_tokio {
    use super::*;
    use crate::batch::{self, Batch, try_transmit};
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::{future::Future, future::poll_fn, pin::Pin, sync::Arc, task::Poll};
    use tokio::time::Sleep;

    fn async_bind(local: SocketAddr) -> io::Result<tokio::net::UdpSocket> {
        let socket = bind(local)?;
        socket.set_nonblocking(true)?;
        tokio::net::UdpSocket::from_std(socket)
    }

    /// Tokio driver. Use [`AsyncSocket::wait`] to share it while waiting for input.
    pub struct AsyncSocket {
        core: Core,
        /// Shared with every [`Wait`].
        socket: Arc<tokio::net::UdpSocket>,
        batch: Batch,
        sleep: Pin<Box<Sleep>>,
        /// When `sleep` fires.
        armed: Instant,
        trial: Option<Trial>,
        /// How the last one ended.
        switched: Option<bool>,
    }

    /// A session has moved to another socket, and the peer has not been heard there yet.
    struct Trial {
        id: ConnId,
        until: Instant,
        /// What had arrived before.
        received: u64,
        /// The way back.
        socket: Arc<tokio::net::UdpSocket>,
        peer: SocketAddr,
        local: SocketAddr,
        keep: bool,
        /// Time is up, but what came meanwhile may not have been read yet.
        last: bool,
    }

    /// See [`AsyncSocket::wait`].
    pub struct Wait {
        socket: Arc<tokio::net::UdpSocket>,
        until: Option<time::Instant>,
    }
    impl Wait {
        /// Returns once a datagram may be there. Cancelling it loses nothing.
        pub async fn readable(&self) -> io::Result<()> {
            self.socket.readable().await
        }
        /// When to call [`AsyncSocket::recv_now`] even if nothing comes. Often far away. `None`
        /// is at once, without a wait: something is left to be sent.
        pub fn until(&self) -> Option<time::Instant> {
            self.until
        }
    }

    impl AsyncSocket {
        /// Accept sessions on `local`. A socket on `[::]` takes IPv4 as well.
        pub async fn listen(local: SocketAddr, config: Config) -> io::Result<Self> {
            Self::on(async_bind(local)?, local, config)
        }
        /// The same on a socket that is bound and not connected, for example one that a
        /// router lets through already. Dial from it with [`Endpoint::connect`].
        pub fn from_std(socket: UdpSocket, config: Config) -> io::Result<Self> {
            let _ = velark_sys::udp::set_receive_buffer(&socket, RECEIVE_BUFFER);
            socket.set_nonblocking(true)?;
            let local = socket.local_addr()?;
            Self::on(tokio::net::UdpSocket::from_std(socket)?, local, config)
        }
        /// Connect this socket to `remote` and dial the holder of `peer` from it, for example
        /// after both have opened their routers for each other. For one session only, and
        /// [`Event::Connected`] or [`Event::Closed`] tells how it went.
        ///
        /// The socket is kept however long the other is silent, since another one would not get
        /// through. Only if the system would then send from another address, because the network
        /// of this one is gone, does the session move to a new socket. That helps if the other
        /// can be reached from anywhere or is in the same network.
        pub async fn dial(&mut self, remote: SocketAddr, peer: PublicKey) -> io::Result<ConnId> {
            if self.core.session.is_some() {
                return Err(ErrorKind::AlreadyExists.into());
            }
            self.socket.connect(remote).await?;
            self.stay(remote);
            let id = self.core.dial(peer, None)?;
            self.send_due(self.core.clock.now()).await;
            Ok(id)
        }
        /// Go on with session `id` from `socket`, to where the peer is for that one. Both ends do
        /// this after they have opened their routers for each other once more, for example since
        /// one of them is in another network now. What was on its way is sent again.
        ///
        /// For a socket with this one session, since others would lose theirs. What `remote` sent
        /// to `socket` before is still read. On error the old socket stays in use.
        ///
        /// The peer may not have come along after all. If nothing of it arrives within two seconds
        /// and two round trips, the session goes back to the old socket, where what the peer sent
        /// meanwhile waits. [`AsyncSocket::switched`] tells how it went.
        pub async fn switch(
            &mut self,
            socket: UdpSocket,
            id: ConnId,
            remote: SocketAddr,
        ) -> io::Result<()> {
            let dialed = match self.core.session {
                Some(session) if session != id => return Err(ErrorKind::NotFound.into()),
                session => session.is_some(),
            };
            let peer = self.core.endpoint.address(id);
            let (Some(stats), Some(peer)) = (self.core.endpoint.stats(id), peer) else {
                return Err(ErrorKind::NotConnected.into());
            };
            if self.trial.is_some() {
                return Err(ErrorKind::ResourceBusy.into());
            }
            let _ = velark_sys::udp::set_receive_buffer(&socket, RECEIVE_BUFFER);
            socket.set_nonblocking(true)?;
            let local = socket.local_addr()?;
            let socket = tokio::net::UdpSocket::from_std(socket)?;
            if dialed {
                socket.connect(remote).await?;
            }
            let now = self.core.clock.now();
            let rtt = Duration::from(stats.smoothed_rtt.unwrap_or_default());
            self.trial = Some(Trial {
                id,
                until: now + TRIAL + rtt * 2,
                received: stats.packets_received,
                socket: self.socket.clone(),
                peer,
                local: self.core.local,
                keep: self.core.rebind.keep,
                last: false,
            });
            self.switched = None;
            self.settle(Arc::new(socket), id, remote, local);
            self.core.trial_at = Some(now + TRIAL_STEP);
            self.core.rebind_by = now + TRIAL_STEP;
            self.send_due(now).await;
            Ok(())
        }
        /// Whether the peer has come to the socket of the last [`AsyncSocket::switch`]. `None`
        /// while that is open, and before the first one.
        pub fn switched(&self) -> Option<bool> {
            self.switched
        }
        /// Use this socket for a session, whose peer is at `remote` for it.
        fn settle(
            &mut self,
            socket: Arc<tokio::net::UdpSocket>,
            id: ConnId,
            remote: SocketAddr,
            local: SocketAddr,
        ) {
            self.batch.restart(&socket);
            self.socket = socket;
            match self.core.session {
                Some(_) => self.hold(remote),
                None => self.core.local = local,
            }
            let now = time::Instant::now();
            self.core.endpoint.peer_moved(now, id, remote);
        }
        /// See whether the peer has come along. If not, go back in the end.
        #[cold]
        fn judge(&mut self, now: Instant) {
            let Some(trial) = &mut self.trial else { return };
            let stats = self.core.endpoint.stats(trial.id);
            let came = stats.as_ref().map(|s| s.packets_received > trial.received);
            self.core.trial_at = None;
            match came {
                Some(false) if now < trial.until || !trial.last => {
                    trial.last = now >= trial.until;
                    self.core.trial_at = Some(now + TRIAL_STEP);
                }
                Some(false) => {
                    if let Some(t) = self.trial.take() {
                        self.settle(t.socket, t.id, t.peer, t.local);
                        self.core.local = t.local;
                        self.core.rebind.keep = t.keep;
                    }
                    self.switched = Some(false);
                }
                // The session may also be over.
                came => {
                    self.trial = None;
                    self.switched = Some(came.is_some());
                }
            }
        }
        /// The socket is now connected to `remote`, and routers let just this one through.
        fn stay(&mut self, remote: SocketAddr) {
            self.hold(remote);
            self.core.set_auto_rebind(Some(REBIND_AFTER.into()));
        }
        fn hold(&mut self, remote: SocketAddr) {
            self.core.remote = Some(remote);
            self.core.source = source(self.socket.local_addr());
            // The address that it has now may be gone later.
            self.core.local = match remote {
                SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
                SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
            };
            self.core.rebind.keep = true;
        }
        /// Give the socket back. Sessions end without a word to the peers.
        /// Fails with `ResourceBusy` if a [`Wait`] still holds this socket.
        pub fn into_std(self) -> io::Result<UdpSocket> {
            let socket = Arc::into_inner(self.socket).ok_or(ErrorKind::ResourceBusy)?;
            socket.into_std()
        }
        fn on(
            socket: tokio::net::UdpSocket,
            local: SocketAddr,
            config: Config,
        ) -> io::Result<Self> {
            Ok(Self {
                core: Core::new(config, local)?,
                batch: Batch::new(),
                socket: Arc::new(socket),
                sleep: Box::pin(tokio::time::sleep(time::Duration::ZERO)),
                armed: Instant::FAR,
                trial: None,
                switched: None,
            })
        }
        /// Bind `local` and establish a session with the holder of `peer` at `remote`.
        pub async fn connect(
            local: SocketAddr,
            remote: SocketAddr,
            peer: PublicKey,
            config: Config,
        ) -> io::Result<(Self, ConnId)> {
            Self::open(local, remote, peer, config, None).await
        }
        /// The same with fewer round trips, see [`Endpoint::connect_early`].
        pub async fn connect_early(
            local: SocketAddr,
            remote: SocketAddr,
            peer: PublicKey,
            config: Config,
            token: Option<ResumeToken>,
            early: Option<(u8, &[u8])>,
        ) -> io::Result<(Self, ConnId)> {
            Self::open(local, remote, peer, config, Some((token, early))).await
        }
        async fn open(
            local: SocketAddr,
            remote: SocketAddr,
            peer: PublicKey,
            config: Config,
            first: Option<First<'_>>,
        ) -> io::Result<(Self, ConnId)> {
            let mut this = Self::listen(local, config).await?;
            this.socket.connect(remote).await?;
            this.core.remote = Some(remote);
            this.core.source = source(this.socket.local_addr());
            let id = this.core.dial(peer, first)?;
            this.send_due(this.core.clock.now()).await;
            let mut outcome = None;
            while outcome.is_none() {
                this.recv(|e| match e {
                    Event::Connected { .. } => outcome = Some(Ok(id)),
                    Event::Closed { reason, .. } => outcome = Some(Err(refused(reason))),
                    Event::Message { .. } => {}
                })
                .await?;
            }
            outcome.unwrap_or_else(|| Err(ErrorKind::TimedOut.into()))?;
            Ok((this, id))
        }
        /// The address that the socket is bound to.
        pub fn local_addr(&self) -> io::Result<SocketAddr> {
            self.socket.local_addr()
        }
        /// The protocol behind the socket, for its settings, keys and counters.
        pub fn endpoint(&mut self) -> &mut Endpoint {
            &mut self.core.endpoint
        }

        /// Move a dialed session to a new socket bound to `local`, for example
        /// after the device changed networks. The server follows after one round
        /// trip and unacknowledged reliable data is sent again. Use
        /// `0.0.0.0:0` or `[::]:0` to let the system choose. On error the old
        /// socket stays in use.
        pub async fn rebind(&mut self, local: SocketAddr) -> io::Result<()> {
            let remote = self.core.remote.ok_or(ErrorKind::NotConnected)?;
            let socket = async_bind(local)?;
            socket.connect(remote).await?;
            // Its options belong to one socket. A datagram it still held counts as lost.
            self.batch.restart(&socket);
            self.socket = Arc::new(socket);
            self.core.local = local;
            self.core.source = source(self.socket.local_addr());
            let now = self.core.rebound();
            self.send_due(now).await;
            Ok(())
        }
        /// The system has told the application that the network changed. Moves a dialed session to a
        /// new socket if it would now send from another address, without waiting for a silence, and
        /// returns whether it did. Costs two system calls and sends nothing if all is as before. Does
        /// nothing for a server.
        pub async fn network_changed(&mut self) -> io::Result<bool> {
            let moved = self.core.session.is_some() && self.core.moved();
            if moved {
                self.rebind(self.core.elsewhere()).await?;
            }
            Ok(moved)
        }
        /// Rebind by itself once the server has been silent for this long while
        /// owing a reply, then with backoff. It keeps the local IP and takes any port.
        /// Much sooner if the system would now send from another address, as on a phone that has
        /// left its Wi-Fi, and without any silence some time after a better network came back.
        /// `None` disables all of it. Clients that bind port 0 start with one second, others with
        /// `None`.
        pub fn set_auto_rebind(&mut self, after: Option<time::Duration>) {
            self.core.set_auto_rebind(after);
        }
        /// Run whatever is due at `now`.
        #[cold]
        fn attend(
            &mut self,
            now: Instant,
            sink: impl FnMut(Event<'_>),
        ) -> impl Future<Output = ()> {
            if self.core.trial_at.is_some_and(|at| at <= now) {
                self.judge(now);
            }
            let silent = self.core.timers(now, sink);
            async move {
                if silent {
                    // Without any network this fails, and the next try comes later.
                    let _ = self.rebind(self.core.elsewhere()).await;
                }
                self.send_due(now).await;
            }
        }

        async fn transmit(&self, n: usize, to: SocketAddr) {
            let connected = self.core.remote.is_some();
            batch::transmit(&self.socket, &self.core.tx[..n], to, connected).await;
        }
        async fn send_due(&mut self, now: Instant) {
            self.send_out(now, false).await;
        }
        async fn send_out(&mut self, now: Instant, all: bool) {
            let Self {
                core,
                socket,
                batch,
                ..
            } = self;
            let connected = core.remote.is_some();
            batch
                .flush(now, &mut core.endpoint, socket, connected, all)
                .await;
        }

        /// Send a message now if congestion control allows, else queue it.
        /// Cancelling this future may lose the message on an unreliable channel.
        pub async fn send(&mut self, id: ConnId, channel: u8, payload: &[u8]) -> io::Result<()> {
            let now = self.core.clock.now();
            self.core.recent = Some(now);
            let (socket, connected) = (&self.socket, self.core.remote.is_some());
            let mut full = false;
            let tx = &mut self.core.tx;
            let (sent, to) = self
                .core
                .endpoint
                .send_at(now, id, channel, payload, false, tx, |data, to| {
                    full = !try_transmit(socket, data, to, connected);
                })
                .map_err(send_error)?;
            match sent {
                Sent::Datagram(n) if full => self.transmit(n, to).await,
                Sent::Datagram(_) => {}
                Sent::Queued => self.send_due(now).await,
            }
            Ok(())
        }

        /// Take a message but send nothing yet. Messages for one session that are
        /// queued before the next [`AsyncSocket::flush`] share datagrams where they fit.
        /// Limits, errors and congestion control are as with [`AsyncSocket::send`].
        /// A call to [`AsyncSocket::recv`] may send them too.
        pub fn queue(&mut self, id: ConnId, channel: u8, payload: &[u8]) -> io::Result<()> {
            let now = self.core.clock.now();
            // It would become the time of sending, if the next call to `recv` sends this.
            self.core.recent = None;
            let tx = &mut self.core.tx;
            self.core
                .endpoint
                .send_at(now, id, channel, payload, true, tx, |_, _| {})
                .map(drop)
                .map_err(send_error)
        }
        /// Send what is queued, as far as congestion control allows. With much of it, this
        /// stops after about 0.1 ms, so that what arrives does not wait. The next call to this or
        /// to [`AsyncSocket::recv`] goes on.
        /// Cancelling this future may lose messages on unreliable channels.
        pub async fn flush(&mut self) -> io::Result<()> {
            self.flush_as(false).await
        }
        /// As [`AsyncSocket::flush`], but without stopping early. For a caller of
        /// [`AsyncSocket::try_recv`] that has stopped although more was waiting. If it sent only
        /// a little after that, a flood would leave it next to no time for sending.
        pub async fn flush_all(&mut self) -> io::Result<()> {
            self.flush_as(true).await
        }
        async fn flush_as(&mut self, all: bool) -> io::Result<()> {
            let now = self.core.clock.now();
            self.core.recent = Some(now);
            self.send_out(now, all).await;
            Ok(())
        }

        /// Like [`AsyncSocket::send`], but never waits for the kernel. False if something is
        /// left to be sent: call [`AsyncSocket::flush`] soon.
        pub fn try_send(&mut self, id: ConnId, channel: u8, payload: &[u8]) -> io::Result<bool> {
            if self.batch.holds_back() {
                // What the kernel had no room for goes first.
                return self.queue(id, channel, payload).map(|()| false);
            }
            let now = self.core.clock.now();
            self.core.recent = Some(now);
            let (socket, connected) = (&self.socket, self.core.remote.is_some());
            let mut full = false;
            let tx = &mut self.core.tx;
            let (sent, to) = self
                .core
                .endpoint
                .send_at(now, id, channel, payload, false, tx, |data, to| {
                    full = !try_transmit(socket, data, to, connected);
                })
                .map_err(send_error)?;
            Ok(match sent {
                Sent::Datagram(n) if full => {
                    self.batch.hold_back(&self.core.tx[..n], to);
                    false
                }
                Sent::Datagram(_) => true,
                Sent::Queued => false,
            })
        }
        /// Like [`AsyncSocket::flush`], but never waits and sends a few datagrams at most, one
        /// by one. False if there may be more: call `flush` soon.
        pub fn try_flush(&mut self) -> bool {
            let now = self.core.clock.now();
            self.core.recent = Some(now);
            let connected = self.core.remote.is_some();
            let endpoint = &mut self.core.endpoint;
            self.batch.try_flush(now, endpoint, &self.socket, connected)
        }

        /// End a session and tell the peer. What was queued is sent first, as far as
        /// congestion control allows.
        pub async fn close(&mut self, id: ConnId, code: u16) -> io::Result<()> {
            self.send_out(self.core.clock.now(), true).await;
            self.core.endpoint.close(id, code);
            self.send_out(self.core.clock.now(), true).await;
            Ok(())
        }

        /// Wait for datagrams or a timer and hand their events to `sink`. One call takes
        /// everything that has arrived, up to a limit, so expect several events.
        ///
        /// Cancel safe: events are delivered as soon as datagrams are taken from
        /// the kernel. Use it in `tokio::select!` with application work.
        pub async fn recv(&mut self, mut sink: impl FnMut(Event<'_>)) -> io::Result<()> {
            let now = self.core.start();
            let mut told = false;
            if self.batch.more || !self.core.at_rest(now) {
                let trial = self.trial.is_some();
                let sink = |e: Event<'_>| {
                    told = true;
                    sink(e);
                };
                self.attend(now, sink).await;
                told |= trial && self.trial.is_none();
            }
            if told {
                // The caller may be waiting for just this, and nothing else may ever come.
                return Ok(());
            }
            let at = match self.batch.more {
                true => now,
                false => self.core.deadline(),
            };
            let mut now = None;
            let result = loop {
                if !self.ready(at).await? {
                    let now = self.core.clock.now();
                    self.attend(now, sink).await;
                    return Ok(());
                }
                let result = self.take_batch(&mut now, &mut sink);
                // Readiness is a guess until a call has failed.
                if !matches!(&result, Err(e) if e.kind() == ErrorKind::WouldBlock) {
                    break result;
                }
            };
            match result {
                Err(e) if !is_quiet(&e) => return Err(e),
                _ => {}
            }
            if let Some(now) = now {
                self.send_due(now).await;
            }
            Ok(())
        }
        /// What [`AsyncSocket::recv`] would wait for, for a program in which several threads
        /// share the socket behind a lock. One of them waits here without the lock, takes it,
        /// and calls [`AsyncSocket::recv_now`]. Meanwhile the others can send.
        ///
        /// Ask again after every use of the socket, which can bring the time forward.
        pub fn wait(&self) -> Wait {
            Wait {
                socket: self.socket.clone(),
                until: match self.batch.more || self.core.endpoint.has_due() {
                    // Such as the first packet of a dial.
                    true => None,
                    false => Some(self.core.clock.show(self.core.deadline())),
                },
            }
        }
        /// Like [`AsyncSocket::recv`], without waiting for datagrams or timers.
        /// False for stale readiness, when neither input nor timers needed attention.
        pub async fn recv_now(&mut self, mut sink: impl FnMut(Event<'_>)) -> io::Result<bool> {
            self.core.recent = None;
            // Before the timers: what waits here may be what they are about, and an
            // acknowledgement that is due can also cover it.
            let mut now = None;
            let found = match self.take_batch(&mut now, &mut sink) {
                Err(e) if e.kind() == ErrorKind::WouldBlock => false,
                Err(e) if !is_quiet(&e) => return Err(e),
                _ => true,
            };
            let now = now.unwrap_or_else(|| self.core.clock.now());
            if self.batch.more || !self.core.at_rest(now) {
                self.attend(now, sink).await;
                return Ok(true);
            }
            Ok(found)
        }
        /// Take what has already arrived, without waiting and without sending, and hand
        /// its events to `sink`. Returns false once nothing is there.
        ///
        /// A server that calls this until it is done, or some number of times, and only
        /// then queues and flushes, puts what it has for one peer into fewer datagrams.
        /// Follow it with [`AsyncSocket::flush`], or with `recv`, so that
        /// acknowledgements leave.
        pub fn try_recv(&mut self, mut sink: impl FnMut(Event<'_>)) -> io::Result<bool> {
            match self.take_batch(&mut None, &mut sink) {
                Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(false),
                Err(e) if !is_quiet(&e) => Err(e),
                _ => Ok(true),
            }
        }
        /// Receive what one call to the kernel gives. `now` is read for the first datagram.
        #[inline]
        fn take_batch(
            &mut self,
            now: &mut Option<Instant>,
            sink: &mut impl FnMut(Event<'_>),
        ) -> io::Result<()> {
            let Self {
                core,
                socket,
                batch,
                ..
            } = self;
            batch.receive(socket, |from, datagram| {
                let now = *now.get_or_insert_with(|| core.clock.now());
                // The peer may be dialed by an address it does not answer from, such
                // as the wildcard. The kernel already checked the source.
                let from = core.remote.unwrap_or(from);
                let reply = core
                    .endpoint
                    .receive_at(now, from, datagram, &mut core.tx, &mut *sink);
                if let Some(n) = reply {
                    // Only handshakes and lost goodbyes are answered here. A full buffer loses one.
                    lossy(socket.try_send_to(&core.tx[..n], from));
                }
            })
        }
        /// Wait for a datagram, or return false at `at`.
        async fn ready(&mut self, at: Instant) -> io::Result<bool> {
            let Self {
                core,
                socket,
                sleep,
                armed,
                ..
            } = self;
            poll_fn(|cx| {
                if let Poll::Ready(result) = socket.poll_recv_ready(cx) {
                    return Poll::Ready(result.map(|()| true));
                }
                // An earlier pending wake-up is harmless, so avoid touching the timer.
                if *armed > at || sleep.is_elapsed() {
                    *armed = at;
                    let at = tokio::time::Instant::from_std(core.clock.show(at));
                    sleep.as_mut().reset(at);
                }
                sleep.as_mut().poll(cx).map(|()| Ok(false))
            })
            .await
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::{ChannelConfig, Identity};

        /// An application that queues, sleeps and queues again, like a game with its ticks. A
        /// message with the time of the call before the sleep would make the path look slow.
        #[tokio::test]
        async fn queued_messages_do_not_leave_with_an_old_time() {
            let any = "127.0.0.1:0".parse().unwrap();
            let (c, s) = (Identity::generate().unwrap(), Identity::generate().unwrap());
            let channels = || vec![ChannelConfig::reliable(1)];
            let config = Config::new(s.clone(), channels()).allow(c.public());
            let mut server = AsyncSocket::listen(any, config).await.unwrap();
            let at = server.local_addr().unwrap();
            tokio::spawn(async move { while server.recv(|_| {}).await.is_ok() {} });
            let config = Config::new(c, channels());
            let connecting = AsyncSocket::connect(any, at, s.public(), config);
            let (mut client, id) = connecting.await.unwrap();
            for _ in 0..3 {
                client.flush().await.unwrap();
                tokio::time::sleep(time::Duration::from_millis(5)).await;
                let queued = client.core.clock.now();
                client.queue(id, 1, b"tick").unwrap();
                // With this time `recv` sends.
                assert!(client.core.start() >= queued);
                while client.endpoint().stats(id).unwrap().queued_bytes > 0 {
                    client.recv(|_| {}).await.unwrap();
                }
            }
        }

        /// The Wi-Fi is back, and the session would stay with mobile data until the end.
        #[tokio::test]
        async fn a_client_goes_back_to_the_network_that_the_system_prefers() {
            let (any, here) = ("0.0.0.0:0", "127.0.0.1:0");
            let (c, s) = (Identity::generate().unwrap(), Identity::generate().unwrap());
            let channels = || vec![ChannelConfig::reliable(1)];
            let config = Config::new(s.clone(), channels()).allow(c.public());
            let server = AsyncSocket::listen(here.parse().unwrap(), config).await;
            let mut server = server.unwrap();
            let at = server.local_addr().unwrap();
            let config = Config::new(c, channels());
            let connecting = AsyncSocket::connect(any.parse().unwrap(), at, s.public(), config);
            let (client, _) = tokio::join!(connecting, async {
                let mut there = false;
                while !there {
                    let on_event = |e: Event<'_>| there |= matches!(e, Event::Connected { .. });
                    server.recv(on_event).await.unwrap();
                }
            });
            let (mut client, id) = client.unwrap();
            let old = client.local_addr().unwrap();
            let ms = time::Duration::from_millis;
            client.core.source = Some([127, 0, 0, 2].into());
            client.core.content = Duration::from_millis(200);
            let start = time::Instant::now();
            let (mut moved, mut came) = (None, 0);
            for sent in 1..=50 {
                client.send(id, 1, b"tick").await.unwrap();
                let end = tokio::time::Instant::now() + ms(20);
                let on_event = |e: Event<'_>| came += u32::from(matches!(e, Event::Message { .. }));
                let mut on_event = on_event;
                let both = async {
                    loop {
                        tokio::select! {
                            r = client.recv(|_| {}) => r.unwrap(),
                            r = server.recv(&mut on_event) => r.unwrap(),
                        }
                    }
                };
                let _ = tokio::time::timeout_at(end, both).await;
                if client.local_addr().unwrap() != old {
                    moved.get_or_insert_with(|| start.elapsed());
                }
                // Each one leaves and arrives, also around the move.
                assert!(came + 3 >= sent, "{came} of {sent}");
            }
            let took = moved.expect("no move");
            assert!(took >= ms(190) && took < ms(600), "{took:?}");
            assert!(client.core.content > Duration::from_millis(200));
        }

        /// Two routers may let just this socket through, so silence is no reason to leave it. A
        /// network that is gone is one.
        #[tokio::test]
        async fn a_dialed_socket_is_kept_until_its_network_is_gone() {
            let here: SocketAddr = "127.0.0.1:0".parse().unwrap();
            let (c, s) = (Identity::generate().unwrap(), Identity::generate().unwrap());
            let channels = || vec![ChannelConfig::reliable(1)];
            let config = Config::new(s.clone(), channels()).allow(c.public());
            let mut server = AsyncSocket::listen(here, config).await.unwrap();
            let socket = UdpSocket::bind(here).unwrap();
            let old = socket.local_addr().unwrap();
            let mut client = AsyncSocket::from_std(socket, Config::new(c, channels())).unwrap();
            let at = server.local_addr().unwrap();
            let id = client.dial(at, s.public()).await.unwrap();
            assert!(client.dial(at, s.public()).await.is_err());
            let (mut from, mut heard) = (None, false);
            while !heard {
                let on_event = |e: Event<'_>| {
                    if let Event::Connected { conn, .. } = e {
                        from = Some(conn);
                    }
                };
                tokio::select! {
                    r = client.recv(|e| heard |= matches!(e, Event::Message { .. })) => r.unwrap(),
                    r = server.recv(on_event) => r.unwrap(),
                }
                if let Some(conn) = from.take() {
                    server.send(conn, 1, b"welcome").await.unwrap();
                }
            }
            drop(server);
            client.send(id, 1, b"hello?").await.unwrap();
            let ms = time::Duration::from_millis;
            let start = time::Instant::now();
            while start.elapsed() < ms(1500) {
                let _ = tokio::time::timeout(ms(10), client.recv(|_| {})).await;
            }
            assert_eq!(client.local_addr().unwrap(), old);
            client.core.source = Some([127, 0, 0, 2].into());
            while client.local_addr().unwrap() == old && start.elapsed() < LONG {
                let _ = tokio::time::timeout(ms(10), client.recv(|_| {})).await;
            }
            assert_ne!(client.local_addr().unwrap(), old);
        }

        /// Both ends leave their sockets for new ones, and what was sent before still arrives.
        #[tokio::test]
        async fn a_session_goes_on_from_other_sockets() {
            let here: SocketAddr = "127.0.0.1:0".parse().unwrap();
            let (c, s) = (Identity::generate().unwrap(), Identity::generate().unwrap());
            let channels = || vec![ChannelConfig::reliable(1)];
            let config = Config::new(s.clone(), channels()).allow(c.public());
            let mut server = AsyncSocket::listen(here, config).await.unwrap();
            let config = Config::new(c, channels());
            let mut client = AsyncSocket::listen(here, config).await.unwrap();
            let at = server.local_addr().unwrap();
            let id = client.dial(at, s.public()).await.unwrap();
            // Not before it is open.
            let early = client.switch(UdpSocket::bind(here).unwrap(), id, at).await;
            assert_eq!(early.unwrap_err().kind(), ErrorKind::NotConnected);
            let mut from = None;
            while from.is_none() || client.endpoint().stats(id).is_none() {
                let on_event = |e: Event<'_>| {
                    if let Event::Connected { conn, .. } = e {
                        from = Some(conn);
                    }
                };
                tokio::select! {
                    r = client.recv(|_| {}) => r.unwrap(),
                    r = server.recv(on_event) => r.unwrap(),
                }
            }
            let from = from.unwrap();
            let [a, b] = [(); 2].map(|()| UdpSocket::bind(here).unwrap());
            let (to_a, to_b) = (a.local_addr().unwrap(), b.local_addr().unwrap());
            client.send(id, 1, b"before").await.unwrap();
            client.switch(b, id, to_a).await.unwrap();
            client.send(id, 1, b"between").await.unwrap();
            server.switch(a, from, to_b).await.unwrap();
            server.send(from, 1, b"after").await.unwrap();
            let (mut there, mut back) = (vec![], vec![]);
            let start = time::Instant::now();
            while (there.len() < 2 || back.is_empty()) && start.elapsed() < LONG {
                let keep = |to: &mut Vec<Vec<u8>>, e: Event<'_>| {
                    if let Event::Message { payload, .. } = e {
                        to.push(payload.to_vec());
                    }
                };
                tokio::select! {
                    r = client.recv(|e| keep(&mut back, e)) => r.unwrap(),
                    r = server.recv(|e| keep(&mut there, e)) => r.unwrap(),
                }
            }
            assert_eq!(there, [&b"before"[..], b"between"]);
            assert_eq!(back, [b"after"]);
            assert_eq!(client.local_addr().unwrap(), to_b);
            assert_eq!(server.endpoint().address(from), Some(to_b));
        }

        /// Two sockets with a session, and its number at each.
        async fn pair() -> ([AsyncSocket; 2], [ConnId; 2]) {
            let here: SocketAddr = "127.0.0.1:0".parse().unwrap();
            let (c, s) = (Identity::generate().unwrap(), Identity::generate().unwrap());
            let channels = || vec![ChannelConfig::reliable(1)];
            let config = Config::new(s.clone(), channels()).allow(c.public());
            let mut server = AsyncSocket::listen(here, config).await.unwrap();
            let at = server.local_addr().unwrap();
            let config = Config::new(c, channels());
            let mut client = AsyncSocket::listen(here, config).await.unwrap();
            let id = client.dial(at, s.public()).await.unwrap();
            let mut from = None;
            while from.is_none() || client.endpoint().stats(id).is_none() {
                let on_event = |e: Event<'_>| {
                    if let Event::Connected { conn, .. } = e {
                        from = Some(conn);
                    }
                };
                tokio::select! {
                    r = client.recv(|_| {}) => r.unwrap(),
                    r = server.recv(on_event) => r.unwrap(),
                }
            }
            ([client, server], [id, from.unwrap()])
        }

        /// The system had suspended the application, and what the peer sent waits.
        #[tokio::test]
        async fn who_slept_during_a_switch_reads_before_it_goes_back() {
            let ([mut client, mut server], [id, from]) = pair().await;
            let here: SocketAddr = "127.0.0.1:0".parse().unwrap();
            let [a, b] = [(); 2].map(|()| UdpSocket::bind(here).unwrap());
            let (to_a, to_b) = (a.local_addr().unwrap(), b.local_addr().unwrap());
            client.switch(b, id, to_a).await.unwrap();
            server.switch(a, from, to_b).await.unwrap();
            let start = time::Instant::now();
            while start.elapsed() < time::Duration::from_millis(2500) {
                let wait = time::Duration::from_millis(20);
                if let Ok(r) = tokio::time::timeout(wait, server.recv(|_| {})).await {
                    r.unwrap();
                }
            }
            assert_eq!(server.switched(), Some(true));
            while client.switched().is_none() {
                client.recv(|_| {}).await.unwrap();
            }
            assert_eq!(client.switched(), Some(true));
            assert_eq!(client.local_addr().unwrap(), to_b);
        }

        #[tokio::test]
        async fn who_goes_back_has_its_settings_again() {
            let ([mut client, _server], [id, _]) = pair().await;
            let here: SocketAddr = "127.0.0.1:0".parse().unwrap();
            client.set_auto_rebind(None);
            client.core.rebind.keep = false;
            client.core.local = client.local_addr().unwrap();
            let before = (client.local_addr().unwrap(), client.core.local);
            let nobody = UdpSocket::bind(here).unwrap();
            let to = nobody.local_addr().unwrap();
            let socket = UdpSocket::bind(here).unwrap();
            client.switch(socket, id, to).await.unwrap();
            assert_eq!(client.core.rebind.after, None);
            let start = time::Instant::now();
            while client.switched().is_none() {
                client.recv(|_| {}).await.unwrap();
            }
            // It is told at once, not with the next thing that happens.
            assert!(start.elapsed() < time::Duration::from_millis(2500));
            assert_eq!(client.switched(), Some(false));
            assert_eq!((client.local_addr().unwrap(), client.core.local), before);
            assert_eq!(client.core.rebind.after, None);
            assert!(!client.core.rebind.keep);
        }

        /// Nothing is on its way that could be missed, so only the application can tell.
        #[tokio::test]
        async fn a_client_moves_when_it_is_told_that_the_network_changed() {
            let (any, here) = ("0.0.0.0:0", "127.0.0.1:0");
            let (c, s) = (Identity::generate().unwrap(), Identity::generate().unwrap());
            let channels = || vec![ChannelConfig::reliable(1)];
            let config = Config::new(s.clone(), channels()).allow(c.public());
            let server = AsyncSocket::listen(here.parse().unwrap(), config).await;
            let mut server = server.unwrap();
            let at = server.local_addr().unwrap();
            let config = Config::new(c, channels());
            let connecting = AsyncSocket::connect(any.parse().unwrap(), at, s.public(), config);
            let mut from = None;
            let (client, _) = tokio::join!(connecting, async {
                while from.is_none() {
                    let on_event = |e: Event<'_>| {
                        if let Event::Connected { conn, .. } = e {
                            from = Some(conn);
                        }
                    };
                    server.recv(on_event).await.unwrap();
                }
            });
            let ((mut client, _), from) = (client.unwrap(), from.unwrap());
            let old = client.local_addr().unwrap();
            assert!(!client.network_changed().await.unwrap());
            assert!(!server.network_changed().await.unwrap());
            assert_eq!(client.local_addr().unwrap(), old);

            client.core.source = Some([127, 0, 0, 2].into());
            assert!(client.network_changed().await.unwrap());
            let new = client.local_addr().unwrap();
            assert_ne!(new, old);
            let start = time::Instant::now();
            while server.endpoint().address(from) != Some(new) {
                assert!(start.elapsed() < LONG, "the server does not follow");
                tokio::select! {
                    r = client.recv(|_| {}) => r.unwrap(),
                    r = server.recv(|_| {}) => r.unwrap(),
                }
            }
            assert!(start.elapsed() < time::Duration::from_secs(1));
            assert!(!client.network_changed().await.unwrap());
        }

        /// A phone that leaves its Wi-Fi was silent for more than a second, although the system
        /// knew at once that it had to send from another address.
        #[tokio::test]
        async fn a_client_that_lost_its_network_does_not_wait_for_long() {
            let (any, here) = ("0.0.0.0:0", "127.0.0.1:0");
            let (c, s) = (Identity::generate().unwrap(), Identity::generate().unwrap());
            let channels = || vec![ChannelConfig::reliable(1)];
            let config = Config::new(s.clone(), channels()).allow(c.public());
            let server = AsyncSocket::listen(here.parse().unwrap(), config).await;
            let mut server = server.unwrap();
            let at = server.local_addr().unwrap();
            let config = Config::new(c, channels());
            let connecting = AsyncSocket::connect(any.parse().unwrap(), at, s.public(), config);
            let mut from = None;
            let (mut client, id) = tokio::join!(connecting, async {
                while from.is_none() {
                    let on_event = |e: Event<'_>| {
                        if let Event::Connected { conn, .. } = e {
                            from = Some(conn);
                        }
                    };
                    server.recv(on_event).await.unwrap();
                }
                server.send(from.unwrap(), 1, b"welcome").await.unwrap();
            })
            .0
            .unwrap();
            let old = client.local_addr().unwrap();
            let mut heard = false;
            while !heard {
                let on_event = |e: Event<'_>| heard |= matches!(e, Event::Message { .. });
                client.recv(on_event).await.unwrap();
            }
            // Nobody answers from now on, and the address was that of a network that is gone.
            drop(server);
            assert_eq!(client.core.source, Some(old.ip()));
            client.core.source = Some([127, 0, 0, 2].into());
            client.send(id, 1, b"hello?").await.unwrap();
            let start = time::Instant::now();
            let ms = time::Duration::from_millis;
            while client.local_addr().unwrap() == old && start.elapsed() < LONG {
                let _ = tokio::time::timeout(ms(10), client.recv(|_| {})).await;
            }
            let took = start.elapsed();
            assert!(took >= ms(90) && took < ms(600), "{took:?}");
            // This one is right, so it gets its second.
            let new = client.local_addr().unwrap();
            while start.elapsed() < took + ms(600) {
                let _ = tokio::time::timeout(ms(10), client.recv(|_| {})).await;
            }
            assert_eq!(client.local_addr().unwrap(), new);
        }

        // Their handshakes fit into the receive buffer of every system.
        const SESSIONS: usize = 40;
        const LONG: time::Duration = time::Duration::from_secs(10);

        /// A socket that has much to send to the other one, and stops as early as it can.
        async fn with_much_to_send() -> (AsyncSocket, tokio::net::UdpSocket) {
            let keys = || Identity::generate().unwrap();
            let any = SocketAddr::from(([127, 0, 0, 1], 0));
            let peer = tokio::net::UdpSocket::bind(any).await.unwrap();
            let config = Config::new(keys(), vec![ChannelConfig::latest(1)]);
            let mut socket = AsyncSocket::listen(any, config).await.unwrap();
            socket.batch.share = time::Duration::ZERO;
            for _ in 0..SESSIONS {
                let (now, to) = (time::Instant::now(), peer.local_addr().unwrap());
                let dialed = socket.endpoint().connect(now, to, keys().public());
                assert!(dialed.is_some());
            }
            (socket, peer)
        }

        #[tokio::test]
        async fn all_is_sent_if_that_is_wanted() {
            let (mut socket, _peer) = with_much_to_send().await;
            socket.flush_all().await.unwrap();
            assert!(!socket.batch.more);
        }

        /// A flush of much stops, and `recv` goes on with it, though nothing arrives that would
        /// wake it. If it waited, the handshakes would be sent again.
        #[tokio::test]
        async fn what_a_flush_leaves_is_sent_without_a_wait() {
            let (mut socket, peer) = with_much_to_send().await;
            let (mut buffer, mut count) = ([0; 2048], 0);
            let mut arrived = || {
                while peer.try_recv_from(&mut buffer).is_ok() {
                    count += 1;
                }
                count
            };
            socket.flush().await.unwrap();
            assert!(socket.batch.more);
            while socket.batch.more {
                assert!(arrived() < SESSIONS);
                let going_on = tokio::time::timeout(LONG, socket.recv(|_| {}));
                going_on.await.expect("it waits").unwrap();
            }
            while arrived() < SESSIONS {
                let more = tokio::time::timeout(LONG, peer.readable());
                more.await.expect("some are missing").unwrap();
            }
            assert_eq!(arrived(), SESSIONS);
        }
    }
}
