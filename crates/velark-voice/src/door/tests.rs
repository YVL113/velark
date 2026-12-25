//! A made-up internet with routers of different kinds. The room and the clients are real.
use super::*;
use crate::{
    chat::{listen, serve},
    reach,
};
use std::{
    collections::VecDeque,
    net::IpAddr,
    sync::{Mutex, atomic::Ordering},
    time::Instant,
};
use tokio::{sync::Mutex as Slow, time::sleep};
use velark_kit::{Limits, Node, PublicKey};

/// Whom a router lets in.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    /// Anybody, once something was sent out.
    Open,
    /// The computers that were sent to.
    Address,
    /// The computers that were sent to, from the port that was sent to.
    Port,
    /// The same, and it shows everybody another port.
    Shifting,
}

struct Router {
    kind: Kind,
    ip: [u8; 4],
    /// Our port outside, and where it was used to.
    out: Vec<(u16, SocketAddr)>,
    inbox: mpsc::UnboundedSender<(Vec<u8>, SocketAddr)>,
}
impl Router {
    fn leave(&mut self, to: SocketAddr) -> SocketAddr {
        let known = self.out.iter().find(|(_, seen)| *seen == to);
        let port = match (self.kind, known) {
            (_, Some((port, _))) => *port,
            (Kind::Shifting, None) => 40_000 + self.out.len() as u16,
            _ => 7001,
        };
        if known.is_none() {
            self.out.push((port, to));
        }
        (self.ip, port).into()
    }
    fn lets_in(&self, port: u16, from: SocketAddr) -> bool {
        self.out.iter().any(|(ours, to)| {
            *ours == port
                && match self.kind {
                    Kind::Open => true,
                    Kind::Address => to.ip() == from.ip(),
                    Kind::Port | Kind::Shifting => *to == from,
                }
        })
    }
}

#[derive(Default)]
struct Internet {
    routers: Vec<Router>,
    /// Loses one datagram of this many. Never with 0.
    loses: usize,
    sent: usize,
    /// What arrived at an address where nobody is.
    astray: Vec<SocketAddr>,
}
type Shared = Arc<Mutex<Internet>>;

/// One computer behind a router of its own.
struct Home {
    net: Shared,
    me: usize,
    inbox: Slow<mpsc::UnboundedReceiver<(Vec<u8>, SocketAddr)>>,
}
fn server(n: u8) -> SocketAddr {
    ([93, 184, 9, n], 3478).into()
}
fn home(net: &Shared, kind: Kind) -> Home {
    let (inbox, taken) = mpsc::unbounded_channel();
    let mut all = net.lock().unwrap();
    let me = all.routers.len();
    all.routers.push(Router {
        kind,
        ip: [93, 184, 7, me as u8 + 1],
        out: vec![],
        inbox,
    });
    Home {
        net: net.clone(),
        me,
        inbox: Slow::new(taken),
    }
}
impl Wire for Home {
    async fn put(&self, data: &[u8], to: SocketAddr) {
        let mut net = self.net.lock().unwrap();
        let from = net.routers[self.me].leave(to);
        net.sent += 1;
        if net.loses > 0 && net.sent.is_multiple_of(net.loses) {
            return;
        }
        if to == server(1) || to == server(2) {
            let answer = binding(&data[8..20], from);
            let _ = net.routers[self.me].inbox.send((answer, to));
            return;
        }
        let there = net.routers.iter().find(|r| to.ip() == IpAddr::from(r.ip));
        match there {
            Some(router) if router.lets_in(to.port(), from) => {
                let _ = router.inbox.send((data.to_vec(), from));
            }
            Some(_) => {}
            None => net.astray.push(to),
        }
    }
    async fn take(&self, into: &mut [u8]) -> (usize, SocketAddr) {
        match self.inbox.lock().await.recv().await {
            Some((data, from)) => {
                into[..data.len()].copy_from_slice(&data);
                (data.len(), from)
            }
            None => std::future::pending().await,
        }
    }
}

/// What a server answers.
fn binding(number: &[u8], at: SocketAddr) -> Vec<u8> {
    let IpAddr::V4(ip) = at.ip() else {
        panic!("not IPv4")
    };
    let mut answer = vec![1, 1, 0, 20];
    answer.extend(COOKIE);
    answer.extend(number);
    // Something it does not know comes first, with padding.
    answer.extend([0x80, 0x22, 0, 2, b'h', b'i', 0, 0]);
    answer.extend([0, 0x20, 0, 8, 0, 1]);
    answer.extend((at.port() ^ 0x2112).to_be_bytes());
    answer.extend(ip.octets().iter().zip(COOKIE).map(|(a, b)| a ^ b));
    answer
}

async fn door(home: Home) -> Result<Door<Home>, NoDoor> {
    Door::over(home, vec![server(1), server(2)]).await
}

struct Hosted {
    key: PublicKey,
    public: SocketAddr,
    knocks: mpsc::Sender<SocketAddr>,
    _open: [Until; 2],
}
/// A room with a door, behind this router.
async fn room(net: &Shared, kind: Kind) -> Hosted {
    let identity = Identity::generate().unwrap();
    let key = identity.public();
    let node = listen("127.0.0.1:0".parse().unwrap(), identity)
        .await
        .unwrap();
    let at = node.local_addr();
    let door = door(home(net, kind)).await.unwrap();
    let public = door.public;
    let (knocks, knocked) = mpsc::channel(8);
    let served = tokio::spawn(async move { drop(serve(node, Arc::new(|_| {})).await) });
    let open = tokio::spawn(door.host(at, knocked, |_| {}));
    Hosted {
        key,
        public,
        knocks,
        _open: [Until(Some(served)), Until(Some(open))],
    }
}

/// Go there from behind this router. The host is told our code after a while, if at all.
async fn go(net: &Shared, kind: Kind, room: &Hosted, tell: bool) -> Option<(Node, Way)> {
    let door = door(home(net, kind)).await.ok()?;
    let way = Way::through(door, room.public, |_| {}).await.unwrap();
    if tell {
        let (knocks, at) = (room.knocks.clone(), way.public);
        tokio::spawn(async move {
            sleep(Duration::from_millis(300)).await;
            let _ = knocks.send(at).await;
        });
    }
    let node = reach::connect(&[], Some(way.dial), room.key);
    let node = timeout(Duration::from_secs(8), node).await.ok()?.unwrap();
    // More than a handshake gets through.
    let name = format!("friend{}", way.public.ip()).replace('.', "-");
    node.join("voice", name.as_bytes()).await.unwrap();
    Some((node, way))
}

#[tokio::test(flavor = "multi_thread")]
async fn friends_get_in_through_the_usual_routers() {
    let mut tries = vec![];
    for host in [Kind::Open, Kind::Address, Kind::Port] {
        for friend in [Kind::Open, Kind::Address, Kind::Port] {
            tries.push(tokio::spawn(async move {
                let net = Shared::default();
                let room = room(&net, host).await;
                let got_in = go(&net, friend, &room, true).await.is_some();
                assert!(got_in, "{friend:?} to {host:?}");
            }));
        }
    }
    for done in tries {
        done.await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_gets_in_without_a_code_unless_the_router_lets_all_in() {
    let net = Shared::default();
    let (strict, open) = (room(&net, Kind::Port).await, room(&net, Kind::Open).await);
    let (kept_out, let_in) = tokio::join!(
        go(&net, Kind::Port, &strict, false),
        go(&net, Kind::Port, &open, false)
    );
    assert!(kept_out.is_none() && let_in.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_router_that_shows_everybody_another_port_is_told_as_such() {
    let net = Shared::default();
    let no = door(home(&net, Kind::Shifting)).await.err();
    assert_eq!(no, Some(NoDoor::Shifting));
    // Nobody at all: the servers are not there.
    let alone = Door::over(home(&net, Kind::Open), vec![([93, 184, 8, 8], 1).into()]).await;
    assert_eq!(alone.err(), Some(NoDoor::Silent));
}

#[tokio::test(flavor = "multi_thread")]
async fn several_friends_at_once_over_a_lossy_network() {
    let net = Shared::default();
    let room = room(&net, Kind::Port).await;
    net.lock().unwrap().loses = 7;
    let (a, b) = tokio::join!(
        go(&net, Kind::Port, &room, true),
        go(&net, Kind::Address, &room, true)
    );
    assert!(a.is_some() && b.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn strangers_take_no_place_and_no_more_than_there_are() {
    let net = Shared::default();
    let sink = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let to = sink.local_addr().unwrap();
    let wire = Arc::new(home(&net, Kind::Open));
    let from = |n: usize| SocketAddr::from(([93, 1, (n >> 8) as u8, n as u8], 9));
    let mut inside = HashMap::new();
    let now = Instant::now();
    for n in 0..MOST_INSIDE {
        assert!(make_room(&mut inside, now, false));
        let way = Inside::new(to, from(n), wire.clone()).await.unwrap();
        inside.insert(from(n), way);
    }
    // All of them are friends and busy, so there is no place, until one has been quiet.
    for way in inside.values() {
        way.proven.store(true, Ordering::Relaxed);
    }
    assert!(!make_room(&mut inside, now, true));
    inside.get_mut(&from(5)).unwrap().seen = now - QUIET;
    assert!(make_room(&mut inside, now, false));
    assert!(inside.len() == MOST_INSIDE - 1 && !inside.contains_key(&from(5)));
}

/// `n` places taken by strangers who keep sending.
async fn full(n: usize) -> HashMap<SocketAddr, Inside> {
    let net = Shared::default();
    let wire = Arc::new(home(&net, Kind::Open));
    let to = "127.0.0.1:9".parse().unwrap();
    let mut inside = HashMap::new();
    for i in 0..n {
        let from = SocketAddr::from(([93, 1, 1, i as u8], 9));
        inside.insert(from, Inside::new(to, from, wire.clone()).await.unwrap());
    }
    inside
}

#[tokio::test(flavor = "multi_thread")]
async fn strangers_who_keep_sending_do_not_keep_friends_out() {
    let mut inside = full(MOST_INSIDE).await;
    let now = Instant::now();
    // Time for a handshake first, unless the host has pasted the code of who comes.
    assert!(!make_room(&mut inside, now, false));
    assert!(make_room(&mut inside, now, true));
    let mut inside = full(MOST_INSIDE).await;
    assert!(make_room(&mut inside, Instant::now() + HANDSHAKE, false));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_friend_who_is_only_quiet_keeps_the_place() {
    let mut inside = full(MOST_INSIDE).await;
    let friend = SocketAddr::from(([93, 1, 1, 0], 9));
    inside[&friend].proven.store(true, Ordering::Relaxed);
    let later = Instant::now() + QUIET * 2;
    for _ in 0..MOST_INSIDE - 1 {
        assert!(make_room(&mut inside, later, false));
        assert!(inside.contains_key(&friend));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_friend_who_falls_silent_is_sent_to_at_once() {
    let inside = full(2).await;
    let friend = SocketAddr::from(([93, 1, 1, 0], 9));
    inside[&friend].proven.store(true, Ordering::Relaxed);
    let now = Instant::now();
    assert_eq!(silent(&inside, now).count(), 0);
    let later: Vec<_> = silent(&inside, now + SILENT).collect();
    assert_eq!(later, [friend], "and not to a made-up address");
}

#[tokio::test(flavor = "multi_thread")]
async fn only_friends_who_are_gone_are_sent_to_again_and_long_enough() {
    let mut inside = full(2).await;
    let friend = SocketAddr::from(([93, 1, 1, 0], 9));
    inside[&friend].proven.store(true, Ordering::Relaxed);
    let pasted = ([93, 2, 2, 2], 5).into();
    let later = Instant::now() + GONE;
    let mut knocking = VecDeque::from([(pasted, later)]);
    forget_gone(&mut inside, &mut knocking, later);
    assert!(inside.is_empty());
    let sent: Vec<_> = knocking.iter().map(|(at, _)| *at).collect();
    assert_eq!(sent, [pasted, friend], "a made-up address is not sent to");
    // As long as their program tries, which is 5 minutes from when it noticed.
    assert!(GONE + (knocking[1].1 - later) >= Limits::default().reconnect);
}

#[tokio::test(flavor = "multi_thread")]
async fn one_computer_cannot_use_up_what_the_room_gives_all_at_the_door() {
    let net = Shared::default();
    let room = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let host = door(home(&net, Kind::Open)).await.unwrap();
    let public = host.public;
    let (_knocks, knocked) = mpsc::channel(8);
    let at = room.local_addr().unwrap();
    let _open = Until(Some(tokio::spawn(host.host(at, knocked, |_| {}))));
    let stranger = home(&net, Kind::Open);
    for _ in 0..100 {
        stranger.put(&[FIRST; FIRST_LONG], public).await;
    }
    let (mut got, mut buf) = (0, [0; LONGEST]);
    while timeout(Duration::from_millis(300), room.recv_from(&mut buf))
        .await
        .is_ok()
    {
        got += 1;
    }
    // Twice as many if a new second began meanwhile.
    assert!((1..=2 * MOST_FIRST).contains(&got), "{got}");
}

#[tokio::test(flavor = "multi_thread")]
async fn one_wrong_answer_does_not_change_the_address() {
    let net = Shared::default();
    let mut door = door(home(&net, Kind::Open)).await.unwrap();
    let real = door.public;
    let other = SocketAddr::from(([93, 184, 6, 6], 7001));
    let number = door.asked.number;
    let told = Mutex::new(vec![]);
    let moved = |at| told.lock().unwrap().push(at);
    let mut hear = |n, at| door.heard(&binding(&number, at), server(n), &moved);
    for _ in 0..3 {
        hear(1, other);
        hear(2, real);
    }
    assert!(told.lock().unwrap().is_empty(), "servers that disagree");
    hear(1, other);
    hear(2, other);
    hear(1, other);
    assert_eq!(*told.lock().unwrap(), [other]);
}

#[test]
fn the_room_calls_data_what_the_door_takes_for_it() {
    // The engine does not say what its first bytes are, so see that they are as we think.
    let wire = include_str!("../../../velark-native/src/wire.rs");
    for (name, value) in [("INIT", "1"), ("DATA", "0x40"), ("DATA_SHORT", "0x41")] {
        let line = format!("const PKT_{name}: u8 = {value};");
        assert!(wire.contains(&line), "{line}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_what_the_engine_sends_first_opens_a_place() {
    let net = Shared::default();
    let room = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let host = door(home(&net, Kind::Open)).await.unwrap();
    let public = host.public;
    let (_knocks, knocked) = mpsc::channel(8);
    let _open = Until(Some(tokio::spawn(host.host(
        room.local_addr().unwrap(),
        knocked,
        |_| {},
    ))));
    let stranger = home(&net, Kind::Open);
    let mut long = vec![FIRST; FIRST_LONG];
    for data in [&[][..], &[0x40; 1300], &[FIRST; 100]] {
        stranger.put(data, public).await;
    }
    stranger.put(&long, public).await;
    long.clear();
    let mut buf = [0; LONGEST];
    let (n, _) = timeout(Duration::from_secs(2), room.recv_from(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(n, FIRST_LONG, "the others came through");
}

#[tokio::test(flavor = "multi_thread")]
async fn knocking_ends_and_goes_only_where_it_was_told() {
    let net = Shared::default();
    let room = room(&net, Kind::Port).await;
    for n in 0..40 {
        let _ = room.knocks.send(([93, 2, 2, n], 5).into()).await;
    }
    sleep(TICK * 3).await;
    let mut asked = net.lock().unwrap().astray.clone();
    asked.sort();
    asked.dedup();
    // The first ones may have been tried before the last were told.
    assert!((MOST_KNOCKING..40).contains(&asked.len()), "{asked:?}");
}

#[test]
fn an_answer_has_to_be_the_servers_own() {
    let at: SocketAddr = "93.184.7.1:7001".parse().unwrap();
    let asked = Asked::new(vec![server(1)]).unwrap();
    let good = binding(&asked.number, at);
    assert_eq!(asked.answer(&good, server(1)), Some(at));
    assert_eq!(asked.answer(&good, server(2)), None, "from elsewhere");
    assert_eq!(asked.answer(&binding(&[7; 12], at), server(1)), None);
    let home = binding(&asked.number, "192.168.1.5:7001".parse().unwrap());
    assert_eq!(
        asked.answer(&home, server(1)),
        None,
        "not an address out there"
    );
    // Whatever is cut or changed does no harm.
    for end in 0..good.len() {
        assert_eq!(asked.answer(&good[..end], server(1)), None, "{end}");
        for value in [0, 1, 0x7f, 0xff] {
            let mut bad = good.clone();
            bad[end] = value;
            let _ = asked.answer(&bad, server(1));
        }
    }
    // An old server only knows the plain form.
    let mut plain = good[..20].to_vec();
    plain.extend([0, 1, 0, 8, 0, 1, 0x1b, 0x59, 93, 184, 7, 1]);
    assert_eq!(asked.answer(&plain, server(1)), Some(at));
}

/// Asks the real servers. Says what kind of network this is, not its address.
#[tokio::test]
#[ignore = "needs the internet"]
async fn the_real_servers_answer() {
    let servers = servers().await;
    println!("{} of {} servers found", servers.len(), SERVERS.len());
    assert!(servers.len() >= 2);
    let started = Instant::now();
    let door = Door::open(0).await;
    let took = started.elapsed();
    println!("took {took:?}: {:?}", door.as_ref().err());
    assert_ne!(door.err(), Some(NoDoor::Silent));
}
