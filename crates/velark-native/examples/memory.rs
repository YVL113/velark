//! What a server holds on the heap: per session, after sessions have gone, and for a peer
//! that does its worst. Endpoints without sockets in simulated time.
//!
//! `memory [sessions|churn|hostile]`, all three without an argument. Numbers are the bytes
//! asked for by the server endpoint, without what the allocator adds to each block and
//! without socket buffers. The tests at the end assert the bounds and run with `cargo test`.
use std::time::{Duration, Instant};
use velark_native::{
    ChannelConfig, Config, ConnId, Endpoint, Event, Identity, MAX_DATAGRAM, PublicKey, Sent,
};
use velark_sys::heap::{Counting, heap};

#[global_allocator]
static HEAP: Counting = Counting;

const SERVER: ([u8; 4], u16) = ([10, 0, 0, 1], 1);
const CLIENT: ([u8; 4], u16) = ([10, 0, 0, 2], 2);
const STEP: Duration = Duration::from_millis(5);
/// The reliable transfer that is in progress on every session.
const TRANSFER: usize = 64 * 1024;
const LATEST: u8 = 1;
const VOICE: u8 = 2;
const EVENTS: u8 = 3;
const BULK: u8 = 4;

/// A game or a call: state, voice, events and a channel for large things.
fn channels() -> Vec<ChannelConfig> {
    vec![
        ChannelConfig::latest(LATEST).early(true),
        // No repair, so that what a hostile client leaves out stays out.
        ChannelConfig::unordered(VOICE).repair(false),
        ChannelConfig::reliable(EVENTS),
        ChannelConfig::reliable(BULK),
    ]
}

/// What the server endpoint has allocated, by looking at the heap around every call to it.
#[derive(Default)]
struct Meter {
    bytes: isize,
    blocks: isize,
    peak: isize,
}
impl Meter {
    fn run<T>(&mut self, f: impl FnOnce() -> T) -> T {
        let before = heap();
        let result = f();
        let after = heap();
        self.bytes += after.bytes - before.bytes;
        self.blocks += after.blocks - before.blocks;
        self.peak = self.peak.max(self.bytes);
        result
    }
}

/// A server, and one client endpoint that can have any number of sessions with it.
struct Rig {
    now: Instant,
    meter: Meter,
    server: Endpoint,
    client: Endpoint,
    identity: Identity,
    key: PublicKey,
    /// Sessions that the server has reported and not reported closed. Never grows within a
    /// call to the server, or the meter would count it.
    open: Vec<ConnId>,
}

fn server_config(identity: Identity, sessions: usize) -> Config {
    let mut config = Config::new(identity, channels());
    config.max_sessions = sessions;
    config.max_half_open = 256;
    config.max_sessions_per_peer = sessions;
    config.handshakes_per_second = 100_000;
    config.quick_handshakes_per_second = 100_000;
    config
}

impl Rig {
    fn new(sessions: usize, adjust: impl FnOnce(&mut Config)) -> Self {
        let now = Instant::now();
        let identity = Identity::generate().expect("identity");
        let client_identity = Identity::generate().expect("identity");
        let key = identity.public();
        let mut config = server_config(identity, sessions);
        config.allowed_peers.insert(client_identity.public());
        adjust(&mut config);
        let open = Vec::with_capacity(sessions);
        let mut meter = Meter::default();
        let server = meter.run(|| Endpoint::new(now, config).expect("server"));
        let client = client(now, client_identity.clone(), sessions, |_| {});
        Self {
            now,
            meter,
            server,
            client,
            identity: client_identity,
            key,
            open,
        }
    }

    fn hand_over(&mut self, data: &mut [u8]) {
        let (now, open, server) = (self.now, &mut self.open, &mut self.server);
        let mut reply = [0; MAX_DATAGRAM];
        let n = self
            .meter
            .run(|| server.receive(now, CLIENT.into(), data, &mut reply, |e| track(open, e)));
        if let Some(n) = n {
            let mut none = [0; MAX_DATAGRAM];
            self.client
                .receive(now, SERVER.into(), &mut reply[..n], &mut none, |_| {});
        }
    }
    /// All that the client has to say goes to the server, unless `keep` drops it.
    fn up(&mut self, keep: &mut impl FnMut(&[u8]) -> bool) {
        let mut out = [0; MAX_DATAGRAM];
        while let Some((n, _)) = self.client.poll_transmit(self.now, &mut out) {
            if keep(&out[..n]) {
                self.hand_over(&mut out[..n]);
            }
        }
    }
    /// The same the other way. Returns nothing to the server.
    fn down(&mut self, deliver: bool) {
        let (mut out, mut none) = ([0; MAX_DATAGRAM], [0; MAX_DATAGRAM]);
        loop {
            let (now, server) = (self.now, &mut self.server);
            let Some((n, _)) = self.meter.run(|| server.poll_transmit(now, &mut out)) else {
                break;
            };
            if deliver {
                self.client
                    .receive(now, SERVER.into(), &mut out[..n], &mut none, |_| {});
            }
        }
    }
    fn tick(&mut self) {
        self.now += STEP;
        let (now, open, server) = (self.now, &mut self.open, &mut self.server);
        self.meter
            .run(|| server.on_timeout(now, |e| track(open, e)));
        self.client.on_timeout(now, |_| {});
    }
    fn run(&mut self, time: Duration) {
        let end = self.now + time;
        while self.now < end {
            self.up(&mut |_| true);
            self.down(true);
            self.tick();
        }
    }

    fn send(&mut self, id: ConnId, channel: u8, payload: &[u8]) -> bool {
        let (now, server) = (self.now, &mut self.server);
        let mut out = [0; MAX_DATAGRAM];
        let sent = self
            .meter
            .run(|| server.send(now, id, channel, payload, &mut out));
        match sent {
            Ok((Sent::Datagram(n), _)) => {
                let mut none = [0; MAX_DATAGRAM];
                self.client
                    .receive(now, SERVER.into(), &mut out[..n], &mut none, |_| {});
                true
            }
            Ok(_) => true,
            Err(_) => false,
        }
    }
    fn client_send(&mut self, id: ConnId, channel: u8, payload: &[u8]) -> bool {
        let mut out = [0; MAX_DATAGRAM];
        match self.client.send(self.now, id, channel, payload, &mut out) {
            Ok((Sent::Datagram(n), _)) => {
                self.hand_over(&mut out[..n]);
                true
            }
            Ok(_) => true,
            Err(_) => false,
        }
    }
}

fn track(open: &mut Vec<ConnId>, event: Event<'_>) {
    match event {
        Event::Connected { conn, .. } => open.push(conn),
        Event::Closed { conn, .. } => open.retain(|c| *c != conn),
        Event::Message { .. } => {}
    }
}

fn client(
    now: Instant,
    identity: Identity,
    sessions: usize,
    adjust: impl FnOnce(&mut Config),
) -> Endpoint {
    let mut config = Config::new(identity, channels());
    config.max_sessions = sessions;
    adjust(&mut config);
    Endpoint::new(now, config).expect("client")
}

// ---- per session ----

struct PerSession {
    idle: isize,
    idle_blocks: isize,
    busy: isize,
    used: isize,
    /// Total after all have left, beyond the empty endpoint.
    left: isize,
}

fn per_session(count: usize) -> PerSession {
    let mut rig = Rig::new(count, |_| {});
    let empty = rig.meter.bytes;
    let n = count as isize;
    // The server's ids, and the client's in the same order of dialing.
    let mut ids = Vec::with_capacity(count);
    while ids.len() < count {
        for _ in ids.len()..count.min(ids.len() + 100) {
            ids.push(
                rig.client
                    .connect(rig.now, SERVER.into(), rig.key)
                    .expect("connect"),
            );
        }
        rig.run(Duration::from_millis(50));
    }
    rig.run(Duration::from_millis(200));
    assert_eq!(rig.open.len(), count);
    let (idle, idle_blocks) = (rig.meter.bytes - empty, rig.meter.blocks);

    // Small messages both ways, a few times.
    let open = rig.open.clone();
    for _ in 0..20 {
        for (&server, &client) in open.iter().zip(&ids) {
            for channel in [LATEST, VOICE, EVENTS] {
                rig.send(server, channel, &[1; 100]);
                rig.client_send(client, channel, &[1; 100]);
            }
        }
        rig.run(Duration::from_millis(20));
    }
    // A transfer each way, caught in the middle: the server's is not yet acknowledged, and
    // of the client's only the first flight has arrived.
    for (&server, &client) in open.iter().zip(&ids) {
        assert!(rig.send(server, BULK, &[2; TRANSFER]));
        assert!(rig.client_send(client, BULK, &[3; TRANSFER]));
    }
    rig.up(&mut |_| true);
    rig.down(false);
    let busy = rig.meter.bytes - empty;

    rig.run(Duration::from_secs(3));
    assert_eq!(rig.open.len(), count);
    let used = rig.meter.bytes - empty;

    for &id in &ids {
        rig.client.close(id, 0);
    }
    // Longer than the idle timeout, for those whose goodbye got lost.
    rig.run(Duration::from_secs(16));
    assert_eq!((rig.open.len(), rig.server.sessions()), (0, 0));
    PerSession {
        idle: idle / n,
        idle_blocks: idle_blocks / n,
        busy: busy / n,
        used: used / n,
        left: rig.meter.bytes - empty,
    }
}

// ---- churn ----

/// `sessions` are set up in each round and leave in one of three ways, and two thirds as
/// many handshakes lead nowhere. Returns what the server holds after each round, when everyone of it is gone.
fn churn(rounds: usize, sessions: usize) -> Vec<isize> {
    let mut rig = Rig::new(1024, |c| {
        c.idle_timeout = Duration::from_secs(1);
        c.keepalive = Some(Duration::from_millis(300));
        c.handshakes_per_second = 1000;
        c.max_half_open = 128;
    });
    let stranger = Identity::generate().expect("identity");
    let mut held = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let identity = rig.identity.clone();
        rig.client = client(rig.now, identity.clone(), sessions, |_| {});
        let mut ids = vec![];
        for i in 0..sessions {
            let (now, to, key) = (rig.now, SERVER.into(), rig.key);
            ids.push(if i % 2 == 0 {
                rig.client.connect(now, to, key).expect("connect")
            } else {
                // With an early message, which the server has to remember.
                let early = Some((LATEST, &b"hello"[..]));
                let dial = rig.client.connect_early(now, to, key, None, early);
                dial.expect("connect")
            });
        }
        rig.run(Duration::from_millis(100));
        assert_eq!(rig.open.len(), sessions);
        for &id in &ids {
            rig.client_send(id, EVENTS, &[1; 200]);
            rig.client_send(id, VOICE, &[1; 200]);
        }
        let open = rig.open.clone();
        for &id in &open {
            rig.send(id, BULK, &[2; 8000]);
        }
        rig.run(Duration::from_millis(100));
        // A third says goodbye, the server says it to another third, and the rest vanish.
        for &id in &ids[..sessions / 3] {
            rig.client.close(id, 0);
        }
        for &id in &open[2 * sessions / 3..] {
            let server = &mut rig.server;
            rig.meter.run(|| server.close(id, 1));
        }
        rig.run(Duration::from_millis(100));

        // Handshakes that are left half done, and refused ones.
        for (identity, count) in [(identity, sessions / 3), (stranger.clone(), sessions / 3)] {
            rig.client = client(rig.now, identity, count, |_| {});
            for _ in 0..count {
                rig.client
                    .connect(rig.now, SERVER.into(), rig.key)
                    .expect("connect");
            }
            let mut out = [0; MAX_DATAGRAM];
            while let Some((n, _)) = rig.client.poll_transmit(rig.now, &mut out) {
                let (now, server) = (rig.now, &mut rig.server);
                let mut reply = [0; MAX_DATAGRAM];
                rig.meter
                    .run(|| server.receive(now, CLIENT.into(), &mut out[..n], &mut reply, |_| {}));
            }
        }
        // Everyone left behind is silent: past the idle and the handshake timeout.
        rig.client = client(rig.now, rig.identity.clone(), 1, |_| {});
        while rig.server.sessions() > 0 {
            rig.run(Duration::from_millis(500));
        }
        assert!(rig.open.is_empty());
        held.push(rig.meter.bytes);
    }
    held
}

// ---- one hostile peer ----

/// What the server holds for one session beyond what it held when the session was new.
struct Attack {
    name: &'static str,
    held: isize,
    promised: usize,
}

/// One session, and what the server holds with it.
fn victim() -> (Rig, ConnId, ConnId, isize) {
    let mut rig = Rig::new(4, |c| c.idle_timeout = Duration::from_secs(60));
    let id = rig
        .client
        .connect(rig.now, SERVER.into(), rig.key)
        .expect("connect");
    rig.run(Duration::from_millis(100));
    let server = rig.open[0];
    let new = rig.meter.bytes;
    rig.meter.peak = new;
    (rig, server, id, new)
}

/// What [`ChannelConfig`]'s defaults allow a peer to make one channel hold: see
/// `Config::receive_memory_per_session`.
fn promised(channel: u8) -> usize {
    let mut config = Config::new(Identity::generate().expect("identity"), channels());
    config.channels.retain(|c| c.id == channel);
    config.receive_memory_per_session()
}

/// Every message lacks its last fragment. Long ones first, then ones of half the length,
/// which take over their buffers.
fn unfinished_messages() -> Attack {
    let (mut rig, _, id, new) = victim();
    for (fragments, messages) in [(8, 60), (4, 150)] {
        for _ in 0..messages {
            rig.client_send(id, VOICE, &vec![1; fragments * 1120]);
            let mut packet = 0;
            rig.up(&mut |data| {
                // Fragments fill their datagrams. What else there is may pass.
                packet += usize::from(data.len() > 1100);
                packet != fragments || data.len() <= 1100
            });
            rig.run(Duration::from_millis(20));
        }
    }
    Attack {
        name: "messages that never get their last fragment",
        held: rig.meter.peak - new,
        promised: promised(VOICE),
    }
}

/// The first segment never arrives, the rest of the window does.
fn unfilled_gap() -> Attack {
    let (mut rig, _, id, new) = victim();
    // The first segment is sent into nothing. When it is sent again it is alone in its
    // datagram, which is larger than all others, so it is dropped each time.
    let mut out = [0; MAX_DATAGRAM];
    let lost = rig.client.send(rig.now, id, BULK, &[1; 1120], &mut out);
    lost.expect("first segment");
    let mut keep = |data: &[u8]| data.len() < 1100;
    for _ in 0..2000 {
        rig.client_send(id, BULK, &[2; 1000]);
        rig.up(&mut keep);
        rig.down(true);
        rig.tick();
    }
    Attack {
        name: "a gap in a reliable channel that is never filled",
        held: rig.meter.peak - new,
        promised: promised(BULK),
    }
}

/// The server has much to say, and the peer never acknowledges any of it.
fn no_acknowledgement(size: usize) -> Attack {
    let (mut rig, server, _, new) = victim();
    // Until all queues are full. Unreliable ones make room instead.
    for _ in 0..5000 {
        for channel in [LATEST, VOICE, EVENTS, BULK] {
            rig.send(server, channel, &vec![1; size]);
        }
        rig.down(false);
    }
    Attack {
        name: match size {
            1 => "never acknowledging, messages of 1 byte",
            _ => "never acknowledging, messages of 8 kB",
        },
        held: rig.meter.peak - new,
        // `queue_bytes` of each channel. Bookkeeping per message comes on top.
        promised: 4 * 256 * 1024,
    }
}

fn attacks() -> [Attack; 4] {
    [
        unfinished_messages(),
        unfilled_gap(),
        no_acknowledgement(8000),
        no_acknowledgement(1),
    ]
}

fn main() {
    let what = std::env::args().nth(1);
    let asked = |name: &str| what.as_deref().is_none_or(|w| w == name);
    if asked("sessions") {
        println!(
            "Bytes for each session on the server, {} channels, {TRANSFER} B transfers",
            channels().len()
        );
        println!("sessions    idle  blocks    busy  after use   all gone, in all");
        for count in [1, 100, 1000, 5000] {
            let p = per_session(count);
            println!(
                "{count:>8} {:>7} {:>7} {:>7} {:>10} {:>18}",
                p.idle, p.idle_blocks, p.busy, p.used, p.left
            );
        }
    }
    if asked("churn") {
        let (rounds, sessions) = (400, 90);
        let held = churn(rounds, sessions);
        println!(
            "\nEvery round {sessions} sessions and 60 handshakes that lead nowhere. Held when all are gone:"
        );
        println!("rounds  sessions so far  bytes");
        for round in [1, 2, 5, 10, 25, 50, 100, 200, 300, 400] {
            println!("{round:>6} {:>16} {:>6}", round * sessions, held[round - 1]);
        }
    }
    if asked("hostile") {
        println!("\nThe most one session made the server hold beyond a new session");
        for a in attacks() {
            println!("{:>8} of {:>8} promised  {}", a.held, a.promised, a.name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_costs_little_and_leaves_little() {
        let p = per_session(16);
        assert!(p.idle < 12 * 1024, "idle {}", p.idle);
        // Two transfers of 64 KiB, one held whole to send it.
        assert!(p.busy < p.idle + 3 * TRANSFER as isize, "busy {}", p.busy);
        assert!(p.used < p.idle + 2 * TRANSFER as isize, "used {}", p.used);
        // Tables of the endpoint keep their size for the next sessions.
        assert!(p.left < 50 * 1024, "left {}", p.left);
    }

    #[test]
    fn memory_stays_flat_while_sessions_come_and_go() {
        let held = churn(6, 24);
        // Lists of what was used fill up to their bounds, a few hundred bytes a session.
        let grown = held[5] - held[2];
        assert!(grown < 3 * 24 * 300, "{held:?}");
        assert!(held[5] < 128 * 1024, "{held:?}");
    }

    #[test]
    fn a_hostile_peer_stays_near_what_is_promised() {
        for a in attacks() {
            // Buffers are up to twice what is counted, and bookkeeping comes on top.
            let most = 2 * a.promised as isize + 512 * 1024;
            assert!(a.held <= most, "{}: {} > {most}", a.name, a.held);
            assert!(a.held > 0, "{} did nothing", a.name);
        }
    }
}
