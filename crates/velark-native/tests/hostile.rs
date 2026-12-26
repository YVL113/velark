//! Attacks through the public sans-I/O endpoint.
use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};
use velark_native::*;

const INIT: usize = 1200;
/// First bytes of the replies to it.
const COOKIE: u8 = 2;
const RESPONSE: u8 = 3;

fn addr(port: u16) -> SocketAddr {
    ([192, 0, 2, 1], port).into()
}
fn channels() -> Vec<ChannelConfig> {
    vec![ChannelConfig::latest(1), ChannelConfig::reliable(2)]
}
fn identity() -> Identity {
    Identity::generate().unwrap()
}

#[derive(Debug, PartialEq, Clone)]
enum Got {
    Connected(ConnId, PublicKey),
    Message(u8, Vec<u8>),
    Closed(CloseReason),
}
struct Peer {
    end: Endpoint,
    addr: SocketAddr,
    got: Vec<Got>,
}
impl Peer {
    fn new(now: Instant, port: u16, config: Config) -> Self {
        Self {
            end: Endpoint::new(now, config).unwrap(),
            addr: addr(port),
            got: vec![],
        }
    }
    /// Feed a datagram and collect everything sent in response.
    fn feed(&mut self, now: Instant, from: SocketAddr, data: &[u8]) -> Vec<Vec<u8>> {
        let mut out = [0; MAX_DATAGRAM];
        let mut data = data.to_vec();
        let got = &mut self.got;
        let reply = self
            .end
            .receive(now, from, &mut data, &mut out, |e| got.push(own(e)));
        let mut sent: Vec<_> = reply.map(|n| out[..n].to_vec()).into_iter().collect();
        sent.extend(self.drain(now));
        sent
    }
    fn drain(&mut self, now: Instant) -> Vec<Vec<u8>> {
        let mut out = [0; MAX_DATAGRAM];
        let mut sent = vec![];
        while let Some((n, _)) = self.end.poll_transmit(now, &mut out) {
            sent.push(out[..n].to_vec());
        }
        sent
    }
    fn message(&mut self, now: Instant, id: ConnId, data: &[u8]) -> Vec<u8> {
        let mut out = [0; MAX_DATAGRAM];
        match self.end.send(now, id, 1, data, &mut out).unwrap().0 {
            Sent::Datagram(n) => out[..n].to_vec(),
            Sent::Queued => panic!("queued"),
        }
    }
    fn tick(&mut self, now: Instant) {
        let got = &mut self.got;
        self.end.on_timeout(now, |e| got.push(own(e)));
    }
}
fn own(e: Event<'_>) -> Got {
    match e {
        Event::Connected { conn, peer } => Got::Connected(conn, peer),
        Event::Message {
            channel, payload, ..
        } => Got::Message(channel, payload.to_vec()),
        Event::Closed { reason, .. } => Got::Closed(reason),
    }
}
/// Exchange datagrams until both sides fall silent.
fn settle(now: Instant, a: &mut Peer, b: &mut Peer, mut to_b: Vec<Vec<u8>>) {
    while !to_b.is_empty() {
        let mut to_a = vec![];
        for d in to_b.drain(..) {
            to_a.extend(b.feed(now, a.addr, &d));
        }
        for d in to_a {
            to_b.extend(a.feed(now, b.addr, &d));
        }
    }
}
struct Pair {
    now: Instant,
    client: Peer,
    server: Peer,
    at_client: ConnId,
    at_server: ConnId,
}
fn pair() -> Pair {
    let now = Instant::now();
    let (c, s) = (identity(), identity());
    let (ck, sk) = (c.public(), s.public());
    let mut client = Peer::new(now, 1, Config::new(c, channels()));
    let mut server = Peer::new(now, 2, Config::new(s, channels()).allow(ck));
    let at_client = client.end.connect(now, server.addr, sk).unwrap();
    let first = client.drain(now);
    settle(now, &mut client, &mut server, first);
    assert_eq!(client.got, [Got::Connected(at_client, sk)]);
    let Got::Connected(at_server, peer) = server.got[0] else {
        panic!("{:?}", server.got)
    };
    assert_eq!(peer, ck);
    client.got.clear();
    server.got.clear();
    Pair {
        now,
        client,
        server,
        at_client,
        at_server,
    }
}

#[test]
fn spoofed_inits_cost_little_state_and_cannot_amplify() {
    let now = Instant::now();
    let (c, s) = (identity(), identity());
    let (ck, sk) = (c.public(), s.public());
    let mut client = Peer::new(now, 1, Config::new(c, channels()));
    let mut server = Peer::new(now, 2, Config::new(s, channels()).allow(ck));
    client.end.connect(now, server.addr, sk).unwrap();
    let init = client.drain(now).remove(0);
    assert_eq!(init.len(), INIT);
    // A recorded request replayed from many addresses opens one session at most.
    for port in 10..5000 {
        let replies = server.feed(now, addr(port), &init);
        assert_eq!(replies.len(), 1);
        assert!(replies[0].len() * 20 < init.len());
        assert_eq!(replies[0][0], if port == 10 { RESPONSE } else { COOKIE });
    }
    assert_eq!(server.end.sessions(), 1);
    // A truncated request gets nothing at all.
    assert!(server.feed(now, addr(1), &init[..INIT - 1]).is_empty());
    // A cookie issued to one address is useless from another.
    let cookie = server.feed(now, client.addr, &init).remove(0);
    let init = client.feed(now, server.addr, &cookie).remove(0);
    let elsewhere = server.feed(now, addr(77), &init);
    assert_eq!(elsewhere[0].len(), cookie.len());
    assert_eq!(server.end.sessions(), 1);
    // Repeats from the right address share one half-open session.
    let first = server.feed(now, client.addr, &init);
    let again = server.feed(now, client.addr, &init);
    assert_eq!((first.len(), &first), (1, &again));
    assert_eq!(server.end.sessions(), 2);
    assert!(
        server.got.is_empty(),
        "not reported before key confirmation"
    );
    server.tick(now + Duration::from_secs(5));
    assert_eq!((server.end.sessions(), server.got.len()), (0, 0));
}

/// The worst case: an attacker holds many recorded requests of allowed clients and sends
/// each from a forged address.
#[test]
fn a_flood_of_forged_requests_leaves_room_for_real_clients() {
    let now = Instant::now();
    let (c, s) = (identity(), identity());
    let sk = s.public();
    let config = Config::new(s, channels()).allow(c.public());
    let (half_open, quick) = (config.max_half_open, config.quick_handshakes_per_second);
    let mut server = Peer::new(now, 2, config);
    let recorded: Vec<_> = (0..300)
        .map(|_| {
            let mut client = Peer::new(now, 1, Config::new(c.clone(), channels()));
            client.end.connect(now, server.addr, sk).unwrap();
            client.drain(now).remove(0)
        })
        .collect();
    let mut answered = 0;
    for second in 0..4 {
        let at = now + Duration::from_secs(second);
        let mut quickly = 0;
        for (i, init) in recorded.iter().enumerate() {
            let reply = server.feed(at, addr(1000 + i as u16), init).remove(0);
            assert!(reply.len() * 20 < init.len());
            quickly += u32::from(reply[0] == RESPONSE && server.end.sessions() > answered);
            answered = server.end.sessions();
        }
        assert!(quickly <= quick);
        assert!(server.end.sessions() * 4 <= half_open);
        // A real client is asked for a cookie and gets in at once.
        let mut client = Peer::new(at, 1, Config::new(c.clone(), channels()));
        client.end.connect(at, server.addr, sk).unwrap();
        let first = client.drain(at);
        settle(at, &mut client, &mut server, first);
        assert!(matches!(server.got.remove(0), Got::Connected(..)));
        let Got::Connected(id, _) = client.got[0] else {
            panic!("{:?}", client.got)
        };
        client.end.close(id, 0);
        for bye in client.drain(at) {
            server.feed(at, client.addr, &bye);
        }
        server.got.clear();
        answered = server.end.sessions();
    }
}

/// Requests that fail to decrypt cost the same public-key work, so they are limited too.
#[test]
fn garbage_requests_use_up_only_the_quick_allowance() {
    let now = Instant::now();
    let (c, s) = (identity(), identity());
    let sk = s.public();
    let mut server = Peer::new(now, 2, Config::new(s, channels()).allow(c.public()));
    let mut client = Peer::new(now, 1, Config::new(c, channels()));
    client.end.connect(now, server.addr, sk).unwrap();
    let init = client.drain(now).remove(0);
    let (mut silent, mut asked) = (0, 0);
    for i in 0..2000u32 {
        let mut bad = init.clone();
        bad[4..8].copy_from_slice(&i.to_be_bytes());
        match server.feed(now, addr(9), &bad).first() {
            None => silent += 1,
            Some(reply) => asked += u32::from(reply[0] == COOKIE),
        }
    }
    // Only public-key work can tell that a request is bad.
    assert_eq!((silent, asked), (50, 1950));
    assert_eq!(server.end.sessions(), 0);
    settle(now, &mut client, &mut server, vec![init]);
    assert!(matches!(client.got[..], [Got::Connected(..)]));
}

#[test]
fn a_quiet_server_answers_at_once_unless_told_to_ask() {
    let now = Instant::now();
    let (c, s) = (identity(), identity());
    for (quick, sessions, first) in [(50, 1024, RESPONSE), (0, 1024, COOKIE), (50, 3, COOKIE)] {
        let mut config = Config::new(s.clone(), channels()).allow(c.public());
        config.quick_handshakes_per_second = quick;
        // With so few sessions, forged requests could take a large part of them.
        config.max_sessions = sessions;
        let mut server = Peer::new(now, 2, config);
        let mut client = Peer::new(now, 1, Config::new(c.clone(), channels()));
        client.end.connect(now, server.addr, s.public()).unwrap();
        let init = client.drain(now).remove(0);
        let reply = server.feed(now, client.addr, &init).remove(0);
        assert_eq!(reply[0], first);
        settle(now, &mut client, &mut server, vec![init]);
        assert!(matches!(server.got[..], [Got::Connected(..)]));
    }
}

#[test]
fn unknown_clients_and_wrong_servers_are_refused() {
    let now = Instant::now();
    let (c, s) = (identity(), identity());
    let sk = s.public();
    let ck = c.public();
    for (allowed, dialled) in [(identity().public(), sk), (ck, identity().public())] {
        let mut client = Peer::new(now, 1, Config::new(c.clone(), channels()));
        let mut server = Peer::new(now, 2, Config::new(s.clone(), channels()).allow(allowed));
        client.end.connect(now, server.addr, dialled).unwrap();
        let first = client.drain(now);
        settle(now, &mut client, &mut server, first);
        assert_eq!(server.end.sessions(), 0);
        assert!(server.got.is_empty() && client.got.is_empty());
        client.tick(now + Duration::from_secs(5));
        assert_eq!(client.got, [Got::Closed(CloseReason::HandshakeTimeout)]);
    }
}

#[test]
fn replayed_tampered_and_misdirected_packets_change_nothing() {
    let mut p = pair();
    let good = p.client.message(p.now, p.at_client, b"hello");
    for i in 0..good.len() {
        let mut bad = good.clone();
        bad[i] ^= 0x10;
        assert!(p.server.feed(p.now, p.client.addr, &bad).is_empty());
        p.server.feed(p.now, p.client.addr, &good[..i]);
    }
    // Authentic data counts wherever it comes from, but the session stays put.
    p.server.feed(p.now, addr(9), &good);
    let delivered = [Got::Message(1, b"hello".to_vec())];
    assert_eq!(p.server.got, delivered);
    assert_eq!(p.server.end.address(p.at_server), Some(p.client.addr));
    p.client.feed(p.now, p.server.addr, &good);
    assert!(p.client.got.is_empty());
    for _ in 0..3 {
        p.server.feed(p.now, p.client.addr, &good);
    }
    assert_eq!(p.server.got, delivered);
    let stats = p.server.end.stats(p.at_server).unwrap();
    assert_eq!(stats.replayed, 3);
    assert!(stats.forged > 0);
}

#[test]
fn reordered_packets_arrive_and_latest_discards_the_older() {
    let mut p = pair();
    let old = p.client.message(p.now, p.at_client, b"old");
    let new = p.client.message(p.now, p.at_client, b"new");
    p.server.feed(p.now, p.client.addr, &new);
    p.server.feed(p.now, p.client.addr, &old);
    assert_eq!(p.server.got, [Got::Message(1, b"new".to_vec())]);
    let stats = p.server.end.stats(p.at_server).unwrap();
    assert_eq!((stats.replayed, stats.forged), (0, 0));
}

#[test]
fn random_datagrams_never_panic_or_create_sessions() {
    let mut p = pair();
    let template = p.client.message(p.now, p.at_client, &[7; 300]);
    let mut x = 0x1234_5678_9abc_def1u64;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    for i in 0..60_000 {
        let len = if i % 50 == 0 {
            INIT
        } else {
            next() as usize % 1400
        };
        let mut d: Vec<u8> = (0..len).map(|_| next() as u8).collect();
        match i % 5 {
            0 if len >= 9 => d[..9].copy_from_slice(&template[..9]),
            1 if len >= 4 => d[..4].copy_from_slice(&[1, b'V', b'N', 3]),
            2 if len >= 1 => d[0] = [1, 2, 3, 0x40, 0x41][next() as usize % 5],
            _ => {}
        }
        for peer in [&mut p.client, &mut p.server] {
            let from = addr(if peer.addr.port() == 1 { 2 } else { 1 });
            peer.feed(p.now, from, &d);
            assert_eq!(peer.end.sessions(), 1);
        }
    }
    assert!(p.client.got.is_empty() && p.server.got.is_empty());
    p.server.feed(p.now, p.client.addr, &template);
    assert_eq!(p.server.got.len(), 1, "the session still works");
}

#[test]
fn session_limits_hold() {
    let now = Instant::now();
    let (c, s) = (identity(), identity());
    let sk = s.public();
    let mut config = Config::new(s, channels()).allow(c.public());
    config.max_half_open = 3;
    config.max_sessions_per_peer = 2;
    let mut server = Peer::new(now, 2, config);
    // Clients that never confirm occupy only the half-open allowance.
    for port in 10..20 {
        let mut client = Peer::new(now, port, Config::new(c.clone(), channels()));
        client.end.connect(now, server.addr, sk).unwrap();
        let init = client.drain(now).remove(0);
        let cookie = server.feed(now, client.addr, &init).remove(0);
        let init = client.feed(now, server.addr, &cookie).remove(0);
        server.feed(now, client.addr, &init);
    }
    assert_eq!(server.end.sessions(), 3);
    let later = now + Duration::from_secs(5);
    server.tick(later);
    assert_eq!(server.end.sessions(), 0);
    // One key opening many sessions only displaces its own oldest ones.
    for i in 0..5 {
        let at = later + Duration::from_millis(i.into());
        let mut client = Peer::new(at, 30 + i, Config::new(c.clone(), channels()));
        client.end.connect(at, server.addr, sk).unwrap();
        let first = client.drain(at);
        settle(at, &mut client, &mut server, first);
        assert_eq!(client.got.len(), 1);
    }
    assert_eq!(server.end.sessions(), 2);
    let superseded = Got::Closed(CloseReason::Superseded);
    assert_eq!(server.got.iter().filter(|g| **g == superseded).count(), 3);
}

#[test]
fn close_and_revoke_end_sessions() {
    let mut p = pair();
    p.client.end.close(p.at_client, 9);
    let bye = p.client.drain(p.now);
    assert_eq!(p.client.end.sessions(), 0);
    p.client.tick(p.now);
    assert_eq!(p.client.got, [Got::Closed(CloseReason::Local)]);
    p.server.feed(p.now, p.client.addr, &bye[0]);
    assert_eq!(p.server.got, [Got::Closed(CloseReason::Peer(9))]);
    assert_eq!(p.server.end.sessions(), 0);

    let mut p = pair();
    let key = p.client.end.public_key();
    p.server.end.revoke(&key);
    p.server.tick(p.now);
    assert_eq!(p.server.got, [Got::Closed(CloseReason::Superseded)]);
    let late = p.client.message(p.now, p.at_client, b"late");
    assert!(p.server.feed(p.now, p.client.addr, &late).is_empty());
    let mut out = [0; MAX_DATAGRAM];
    let gone = p.server.end.send(p.now, p.at_server, 1, b"x", &mut out);
    assert_eq!(gone.unwrap_err(), SendError::NotConnected);
}

#[test]
fn a_lost_goodbye_is_repeated_to_a_peer_that_talks_on() {
    let mut p = pair();
    p.server.end.close(p.at_server, 9);
    let lost = p.server.drain(p.now);
    assert_eq!(lost.len(), 1);
    assert_eq!(p.server.end.sessions(), 0);

    let elsewhere = addr(77);
    let late = p.client.message(p.now, p.at_client, b"still here");
    assert!(p.server.feed(p.now, elsewhere, &late).is_empty());
    let again = p.server.feed(p.now, p.client.addr, &late);
    assert_eq!(again, lost, "nothing is encrypted twice under one number");

    // A flood earns ever fewer answers, and none once the peer must have given up.
    let mut answers = vec![];
    for ms in 0..20_000 {
        let at = p.now + Duration::from_millis(ms);
        if !p.server.feed(at, p.client.addr, &late).is_empty() {
            answers.push(ms);
        }
    }
    assert!((5..10).contains(&answers.len()), "{answers:?}");
    assert!(answers.iter().all(|ms| *ms < 15_000), "{answers:?}");

    p.client.feed(p.now, p.server.addr, &again[0]);
    assert_eq!(p.client.got, [Got::Closed(CloseReason::Peer(9))]);
}

/// A client whose channel the server does not have, so its first message ends the session.
#[test]
fn whoever_breaks_the_protocol_is_told_even_if_the_first_goodbye_is_lost() {
    let now = Instant::now();
    let (c, s) = (identity(), identity());
    let (ck, sk) = (c.public(), s.public());
    let other = vec![ChannelConfig::latest(9)];
    let mut client = Peer::new(now, 1, Config::new(c, channels()));
    let mut server = Peer::new(now, 2, Config::new(s, other).allow(ck));
    let id = client.end.connect(now, server.addr, sk).unwrap();
    let first = client.drain(now);
    settle(now, &mut client, &mut server, first);
    let last = client.message(now, id, b"a");
    let more = client.message(now, id, b"b");

    let lost = server.feed(now, client.addr, &last);
    assert_eq!(server.got.pop(), Some(Got::Closed(CloseReason::Protocol)));
    assert_eq!((lost.len(), server.end.sessions()), (1, 0));
    // It costs the server no more than it got, and nobody else can ask for it.
    assert!(lost[0].len() <= last.len());
    assert!(server.feed(now, addr(66), &more).is_empty());
    let again = server.feed(now, client.addr, &more);
    assert_eq!(again, lost);
    // Told at once and only once, and it does not answer.
    assert!(client.feed(now, server.addr, &again[0]).is_empty());
    let told = Got::Closed(CloseReason::Peer(CloseReason::VIOLATION));
    assert_eq!(client.got.pop(), Some(told));
    assert_eq!(client.end.sessions(), 0);
}

/// Only the address that the session is at hears of it.
#[test]
fn a_violation_from_a_new_address_is_not_answered() {
    let now = Instant::now();
    let (c, s) = (identity(), identity());
    let (ck, sk) = (c.public(), s.public());
    let other = vec![ChannelConfig::latest(9)];
    let mut client = Peer::new(now, 1, Config::new(c, channels()));
    let mut server = Peer::new(now, 2, Config::new(s, other).allow(ck));
    let id = client.end.connect(now, server.addr, sk).unwrap();
    let first = client.drain(now);
    settle(now, &mut client, &mut server, first);
    let last = client.message(now, id, b"a");
    assert!(server.feed(now, addr(66), &last).is_empty());
    assert_eq!(server.got.pop(), Some(Got::Closed(CloseReason::Protocol)));
}

#[test]
fn bad_configuration_is_rejected() {
    let now = Instant::now();
    let twice = vec![ChannelConfig::latest(1), ChannelConfig::reliable(1)];
    let huge = vec![ChannelConfig::latest(1).max_message(usize::MAX)];
    for channels in [twice, huge, vec![ChannelConfig::reliable(1).window(0)]] {
        let e = Endpoint::new(now, Config::new(identity(), channels)).err();
        assert_eq!(e, Some(ConfigError::Channels));
    }
    let mut config = Config::new(identity(), channels());
    config.idle_timeout = Duration::from_secs(3600);
    assert!(Endpoint::new(now, config).is_err());
    let mut config = Config::new(identity(), channels());
    config.padding = 1201;
    assert!(Endpoint::new(now, config).is_err());
    for size in [1199, MAX_DATAGRAM + 1] {
        let mut config = Config::new(identity(), channels());
        config.max_datagram = size;
        assert!(Endpoint::new(now, config).is_err());
    }
}

/// Each session keeps its own timers, also in a slot that was used before.
#[test]
fn a_silent_session_ends_on_time_and_leaves_others_alone() {
    let now = Instant::now();
    let (c, s) = (identity(), identity());
    let sk = s.public();
    let mut config = Config::new(s, channels()).allow(c.public());
    config.idle_timeout = Duration::from_secs(4);
    config.keepalive = None;
    let mut server = Peer::new(now, 2, config);
    let join = |at: Instant, port, server: &mut Peer| {
        let mut client = Peer::new(at, port, Config::new(c.clone(), channels()));
        let id = client.end.connect(at, server.addr, sk).unwrap();
        let first = client.drain(at);
        settle(at, &mut client, server, first);
        assert_eq!(client.got, [Got::Connected(id, sk)]);
        (client, id)
    };
    let (mut talking, id) = join(now, 10, &mut server);
    join(now, 11, &mut server);
    let mut ended = vec![];
    for ms in (0..12_000).step_by(50) {
        let at = now + Duration::from_millis(ms);
        if ms == 6000 {
            join(at, 12, &mut server);
        }
        let hello = talking.message(at, id, b"here");
        for reply in server.feed(at, talking.addr, &hello) {
            talking.feed(at, server.addr, &reply);
        }
        // As a driver does: only when the endpoint asks for it.
        if server.end.next_timeout().is_some_and(|t| t <= at) {
            server.tick(at);
        }
        for reply in server.drain(at) {
            talking.feed(at, server.addr, &reply);
        }
        if server.got.contains(&Got::Closed(CloseReason::Idle)) {
            ended.push(ms);
        }
        server.got.clear();
    }
    assert_eq!(ended.len(), 2, "{ended:?}");
    assert!((4000..=4100).contains(&ended[0]), "{ended:?}");
    assert!((10_000..=10_100).contains(&ended[1]), "{ended:?}");
    assert_eq!(server.end.sessions(), 1);
}

fn from(ip: [u8; 4], port: u16) -> SocketAddr {
    (ip, port).into()
}
/// Dial from `at` and exchange everything. Returns whether the client got in.
fn enter(now: Instant, server: &mut Peer, at: SocketAddr, id: Identity) -> Option<Peer> {
    let key = server.end.public_key();
    let mut client = Peer::new(now, 1, Config::new(id, channels()));
    client.addr = at;
    client.end.connect(now, server.addr, key).unwrap();
    let first = client.drain(now);
    settle(now, &mut client, server, first);
    matches!(client.got[..], [Got::Connected(..)]).then_some(client)
}

#[test]
fn strangers_enter_only_if_invited_and_only_so_many() {
    let now = Instant::now();
    let (s, friend) = (identity(), identity());
    let base = Config::new(s, channels()).allow(friend.public());
    let mut closed = Peer::new(now, 2, base.clone());
    assert!(enter(now, &mut closed, from([10, 0, 0, 1], 1), identity()).is_none());

    let mut config = base;
    config.max_strangers = 6;
    config.max_strangers_per_host = 2;
    let mut server = Peer::new(now, 2, config);
    let mut inside = vec![];
    // Two from each address, whatever port they use.
    for (i, port) in (0..4u8).flat_map(|i| [(i, 1), (i, 2), (i, 3)]) {
        let id = identity();
        let key = id.public();
        let got_in = enter(now, &mut server, from([10, 0, 0, i], port), id).is_some();
        assert_eq!(got_in, port < 3 && i < 3, "host {i} port {port}");
        if got_in {
            assert!(!server.end.is_allowed(&key));
            inside.push(key);
        }
    }
    assert_eq!(server.end.sessions(), 6);
    // Known clients are not affected, not even at a crowded address.
    assert!(enter(now, &mut server, from([10, 0, 0, 0], 9), friend).is_some());
    // One that becomes known makes room for another stranger, and stays.
    server.end.allow(inside[0]);
    assert!(enter(now, &mut server, from([10, 0, 0, 0], 4), identity()).is_some());
    assert!(enter(now, &mut server, from([10, 0, 0, 0], 5), identity()).is_none());
    assert_eq!(server.end.sessions(), 8);
    // Without strangers in the way of the count, a revoked key ends its session.
    server.end.revoke(&inside[0]);
    assert_eq!(server.end.sessions(), 7);
}

#[test]
fn one_ipv6_network_counts_as_one_host() {
    let now = Instant::now();
    let mut config = Config::new(identity(), channels());
    config.max_strangers = 100;
    config.max_strangers_per_host = 3;
    let mut server = Peer::new(now, 2, config);
    let mut enter = |ip: &str| {
        let at = SocketAddr::new(ip.parse().unwrap(), 7);
        enter(now, &mut server, at, identity()).is_some()
    };
    let near = ["2001:db8:1:1::1", "2001:db8:1:1::2", "2001:db8:1:1:ffff::3"];
    assert!(near.into_iter().all(&mut enter));
    assert!(!enter("2001:db8:1:1:1:2:3:4"));
    assert!(enter("2001:db8:1:2::1"));
    assert!(enter("::ffff:10.0.0.1"));
}

#[test]
fn a_crowd_of_strangers_leaves_room_for_known_clients() {
    let now = Instant::now();
    let friend = identity();
    let mut config = Config::new(identity(), channels()).allow(friend.public());
    config.max_strangers = 500;
    config.handshakes_per_second = 10_000;
    let half_open = config.max_half_open;
    let mut server = Peer::new(now, 2, config);
    let key = server.end.public_key();
    // Each proves its address and then never finishes.
    for i in 0..200u16 {
        let mut client = Peer::new(now, 1, Config::new(identity(), channels()));
        client.addr = from([10, 1, (i >> 8) as u8, i as u8], 1);
        client.end.connect(now, server.addr, key).unwrap();
        let init = client.drain(now).remove(0);
        for reply in server.feed(now, client.addr, &init) {
            if reply[0] == COOKIE {
                let again = client.feed(now, server.addr, &reply).remove(0);
                server.feed(now, client.addr, &again);
            }
        }
    }
    assert_eq!(server.end.sessions(), half_open / 2);
    assert!(enter(now, &mut server, from([10, 2, 0, 1], 1), friend).is_some());
}

#[test]
fn early_messages_of_strangers_are_not_delivered() {
    let now = Instant::now();
    let early = || vec![ChannelConfig::reliable(2).early(true)];
    let mut config = Config::new(identity(), early());
    config.max_strangers = 4;
    let mut server = Peer::new(now, 2, config);
    let key = server.end.public_key();
    let mut client = Peer::new(now, 1, Config::new(identity(), early()));
    let first = Some((2, &b"let me in"[..]));
    let dialed = client.end.connect_early(now, server.addr, key, None, first);
    assert!(dialed.is_ok());
    // An early message needs a cookie first, then the server answers for good.
    let init = client.drain(now).remove(0);
    let cookie = server.feed(now, client.addr, &init).remove(0);
    let init = client.feed(now, server.addr, &cookie).remove(0);
    let response = server.feed(now, client.addr, &init).remove(0);
    assert_eq!((cookie[0], response[0]), (COOKIE, RESPONSE));
    assert!(server.got.is_empty(), "{:?}", server.got);
    // It arrives as an ordinary message once the client has proved who it is.
    let proof = client.feed(now, server.addr, &response);
    settle(now, &mut client, &mut server, proof);
    assert!(matches!(server.got[0], Got::Connected(..)));
    assert_eq!(server.got[1..], [Got::Message(2, b"let me in".to_vec())]);
}

#[test]
fn forged_requests_do_not_use_up_the_share_of_their_victim() {
    let now = Instant::now();
    let mut config = Config::new(identity(), channels());
    config.max_strangers = 100;
    config.max_strangers_per_host = 2;
    let mut server = Peer::new(now, 2, config);
    let key = server.end.public_key();
    let victim = from([10, 0, 0, 1], 1);
    // The answers go to the victim, so whoever forges these can never finish them.
    for _ in 0..5 {
        let mut forger = Peer::new(now, 1, Config::new(identity(), channels()));
        forger.end.connect(now, server.addr, key).unwrap();
        let init = forger.drain(now).remove(0);
        assert_eq!(server.feed(now, victim, &init)[0][0], RESPONSE);
    }
    assert_eq!(server.end.sessions(), 5);
    assert!(enter(now, &mut server, victim, identity()).is_some());
    assert!(enter(now, &mut server, victim, identity()).is_some());
    assert!(enter(now, &mut server, victim, identity()).is_none());
}
