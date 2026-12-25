//! Everything at once, over real sockets and through the public API only.
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, task::JoinHandle, time::timeout};
use velark_kit::{
    CallError, Event, FrameKind, Grade, Identity, JoinError, Limits, MemberId, Node, PublicKey,
    Reason, Room, RoomError, RoomId, StreamKind,
};

const ECHO: u16 = 1;
/// Body: the length of the room name, the name, the key and the value.
const SET: u16 = 2;
const STRANGER: u8 = 7;
const KICKED: u8 = 9;
/// Longer than anything here should take, even on a busy machine.
const PATIENCE: Duration = Duration::from_secs(10);
const CALL: Duration = Duration::from_secs(8);

async fn soon<T>(what: &str, f: impl Future<Output = T>) -> T {
    let done = timeout(PATIENCE, f).await;
    done.unwrap_or_else(|_| panic!("stuck: {what}"))
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap()
}

// ---- the application of the server ----

#[derive(Default)]
struct Host {
    rooms: HashMap<String, Room>,
    joined: usize,
    left: usize,
    ended: Vec<Reason>,
}

struct Server {
    addr: std::net::SocketAddr,
    key: PublicKey,
    host: Arc<Mutex<Host>>,
    stall: mpsc::Sender<Duration>,
    app: JoinHandle<()>,
}

impl Server {
    /// Knows the keys of `friends`. One more may connect, but may not join.
    async fn start(friends: &[Identity]) -> Self {
        let identity = Identity::generate().unwrap();
        let key = identity.public();
        let mut limits = Limits::default();
        limits.strangers = 1;
        let known: Vec<PublicKey> = friends.iter().map(Identity::public).collect();
        let local = "127.0.0.1:0".parse().unwrap();
        let node = Node::listen(local, identity, known.clone(), limits)
            .await
            .unwrap();
        let addr = node.local_addr();
        let host = Arc::new(Mutex::new(Host::default()));
        let (stall, stalls) = mpsc::channel(1);
        let app = tokio::spawn(application(node, known, host.clone(), stalls));
        Self {
            addr,
            key,
            host,
            stall,
            app,
        }
    }
    fn room(&self, name: &str) -> Room {
        lock(&self.host).rooms[name].clone()
    }
    async fn until(&self, what: &str, done: impl Fn(&Host) -> bool) {
        soon(what, async {
            while !done(&lock(&self.host)) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.app.abort();
    }
}

async fn application(
    mut node: Node,
    known: Vec<PublicKey>,
    host: Arc<Mutex<Host>>,
    mut stalls: mpsc::Receiver<Duration>,
) {
    loop {
        let event = tokio::select! {
            biased;
            Some(how_long) = stalls.recv() => {
                tokio::time::sleep(how_long).await;
                continue;
            }
            event = node.next() => event.unwrap(),
        };
        match event {
            Event::Disconnected { reason, .. } => lock(&host).ended.push(reason),
            Event::JoinRequest(ask) => {
                if known.contains(&ask.key()) {
                    if let Ok((room, _)) = ask.accept().await {
                        lock(&host).rooms.insert(ask.room().into(), room);
                    }
                } else {
                    ask.refuse(STRANGER).await.unwrap();
                }
            }
            Event::MemberJoined { .. } => lock(&host).joined += 1,
            Event::MemberLeft { .. } => lock(&host).left += 1,
            Event::Message { room, from, body } => {
                // Whoever was the last one there may be gone by now.
                match room.send_to_others(from, &body).await {
                    Ok(()) | Err(RoomError::Gone) => {}
                    Err(e) => panic!("could not relay: {e}"),
                }
            }
            Event::Call(call) if call.method() == ECHO => {
                let body = call.body().to_vec();
                call.answer(&body).await.unwrap();
            }
            Event::Call(call) if call.method() == SET => {
                let (&length, rest) = call.body().split_first().unwrap();
                let (name, rest) = rest.split_at(length.into());
                let name = String::from_utf8(name.to_vec()).unwrap();
                let (key, value) = rest.split_first_chunk().unwrap();
                let room = lock(&host).rooms[&name].clone();
                room.set(u32::from_be_bytes(*key), value).await.unwrap();
                call.answer(b"").await.unwrap();
            }
            _ => {}
        }
    }
}

fn set(room: &str, key: u32, value: &[u8]) -> Vec<u8> {
    let mut body = vec![room.len() as u8];
    body.extend(room.bytes());
    body.extend(key.to_be_bytes());
    body.extend(value);
    body
}

// ---- clients ----

/// All that a client has heard.
#[derive(Default)]
struct Seen {
    messages: Vec<(RoomId, MemberId, Vec<u8>)>,
    state: BTreeMap<(RoomId, u32), Vec<u8>>,
    frames: Vec<(RoomId, MemberId, u32, Instant)>,
    streams_closed: usize,
    joined: Vec<(RoomId, MemberId)>,
    left: Vec<(RoomId, MemberId)>,
    removed: Vec<(RoomId, u8)>,
}
impl Seen {
    fn said_by(&self, who: MemberId) -> Vec<&[u8]> {
        let theirs = self.messages.iter().filter(|m| m.1 == who);
        theirs.map(|m| m.2.as_slice()).collect()
    }
    fn heard(&self, who: MemberId) -> usize {
        self.frames.iter().filter(|f| f.1 == who).count()
    }
}

struct Client {
    node: Node,
    seen: Seen,
}

impl Client {
    async fn connect(server: &Server, identity: &Identity) -> Self {
        let dial = Node::connect(server.addr, server.key, identity.clone(), Limits::default());
        Self {
            node: soon("connect", dial).await.unwrap(),
            seen: Seen::default(),
        }
    }
    async fn join(&self, room: &str) -> (Room, MemberId) {
        let room = soon("join", self.node.join(room, b"")).await.unwrap();
        let me = room.me().await.unwrap();
        (room, me)
    }
    /// Listen until `done` says so.
    async fn until(&mut self, what: &str, done: impl Fn(&Seen) -> bool) {
        let seen = &mut self.seen;
        let node = &mut self.node;
        soon(what, async {
            while !done(seen) {
                match node.next().await.unwrap() {
                    Event::Message { room, from, body } => {
                        seen.messages.push((room.id(), from, body));
                    }
                    Event::State { room, key, value } => match value {
                        Some(value) => drop(seen.state.insert((room.id(), key), value)),
                        None => drop(seen.state.remove(&(room.id(), key))),
                    },
                    Event::Stream {
                        room, from, frame, ..
                    } => seen
                        .frames
                        .push((room.id(), from, frame.number, Instant::now())),
                    Event::StreamClosed { .. } => seen.streams_closed += 1,
                    Event::MemberJoined { room, member, .. } => {
                        seen.joined.push((room.id(), member));
                    }
                    Event::MemberLeft { room, member, .. } => seen.left.push((room.id(), member)),
                    Event::Removed { room, code } => seen.removed.push((room.id(), code)),
                    Event::Disconnected { reason, .. } => panic!("disconnected: {reason:?}"),
                    _ => {}
                }
            }
        })
        .await;
    }
}

fn friends<const N: usize>() -> [Identity; N] {
    std::array::from_fn(|_| Identity::generate().unwrap())
}

/// Say something in frames of 20 ms, then close the stream.
async fn talk(room: Room, frames: u32) -> JoinHandle<()> {
    let stream = room.open_stream(StreamKind::Voice).await.unwrap();
    tokio::spawn(async move {
        let start = Instant::now();
        let mut beat = tokio::time::interval(Duration::from_millis(20));
        for _ in 0..frames {
            beat.tick().await;
            // A full queue drops the frame, which the listeners count.
            let _ = stream.push(start.elapsed(), &[1; 320]);
        }
    })
}

/// Most of them: a busy machine may make some late, and late voice is dropped.
fn most(frames: u32) -> usize {
    frames as usize * 3 / 4
}

fn numbered(who: &str, count: u32) -> Vec<Vec<u8>> {
    (0..count)
        .map(|i| format!("{who} {i}").into_bytes())
        .collect()
}

async fn say(room: &Room, lines: &[Vec<u8>]) {
    for line in lines {
        room.send(line).await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

// ---- the tests ----

#[tokio::test]
async fn everything_at_once_in_one_room() {
    let ids = friends::<4>();
    let server = Server::start(&ids).await;
    let ann = Client::connect(&server, &ids[0]).await;
    let mut bob = Client::connect(&server, &ids[1]).await;
    let mut cyd = Client::connect(&server, &ids[2]).await;
    let (room_a, a) = ann.join("lobby").await;
    let (room_b, b) = bob.join("lobby").await;
    let (room_c, c) = cyd.join("lobby").await;

    // A stranger gets as far as asking.
    let stranger = Client::connect(&server, &Identity::generate().unwrap()).await;
    let refused = soon("stranger", stranger.node.join("lobby", b"")).await;
    assert_eq!(refused.unwrap_err(), JoinError::Refused(STRANGER));

    let (from_ann, from_bob) = (numbered("ann", 40), numbered("bob", 40));
    let voice = talk(room_a.clone(), 50).await;
    let calls = async {
        for i in 0..20u32 {
            let body = i.to_be_bytes();
            let echo = cyd.node.call(ECHO, &body, CALL).await;
            assert_eq!(echo.unwrap(), body);
            // Five keys, written four times each. Only the last value has to arrive.
            let body = set("lobby", i % 5, &body);
            cyd.node.call(SET, &body, CALL).await.unwrap();
        }
    };
    let join_later = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let dan = Client::connect(&server, &ids[3]).await;
        let (room, _) = dan.join("lobby").await;
        (dan, room)
    };
    let ((), (), (), (mut dan, _room_d)) = tokio::join!(
        say(&room_a, &from_ann),
        say(&room_b, &from_bob),
        calls,
        join_later
    );
    voice.await.unwrap();

    let last: Vec<_> = (15..20u32).map(|i| i.to_be_bytes().to_vec()).collect();
    let converged = |s: &Seen| s.state.values().eq(last.iter());
    cyd.until("cyd hears all", |s| {
        s.said_by(a).len() == 40
            && s.said_by(b).len() == 40
            && s.streams_closed == 1
            && converged(s)
    })
    .await;
    assert_eq!(cyd.seen.said_by(a), from_ann);
    assert_eq!(cyd.seen.said_by(b), from_bob);
    assert!(cyd.seen.heard(a) >= most(50), "{}", cyd.seen.heard(a));
    assert!(cyd.seen.frames.windows(2).all(|w| w[0].2 < w[1].2));
    bob.until("bob hears ann", |s| {
        s.said_by(a).len() == 40 && s.streams_closed == 1 && converged(s)
    })
    .await;
    assert_eq!(bob.seen.said_by(a), from_ann);
    assert!(bob.seen.said_by(b).is_empty(), "nobody hears themselves");
    dan.until("the newcomer converges", converged).await;

    // Someone leaves and comes back as a new member.
    room_c.leave().await.unwrap();
    dan.until("cyd left", |s| s.left.iter().any(|x| x.1 == c))
        .await;
    let (room_c, c2) = cyd.join("lobby").await;
    assert_ne!(c, c2);
    dan.until("cyd is back", |s| s.joined.iter().any(|x| x.1 == c2))
        .await;

    server.room("lobby").kick(b, KICKED).await.unwrap();
    bob.until("bob is put out", |s| !s.removed.is_empty()).await;
    assert_eq!(bob.seen.removed, [(room_b.id(), KICKED)]);
    assert_eq!(room_b.send(b"let me in").await, Err(RoomError::Gone));
    let heard_before = bob.seen.messages.len();
    room_c.send(b"is bob gone").await.unwrap();
    dan.until("talk goes on", |s| !s.said_by(c2).is_empty())
        .await;
    assert!(dan.seen.left.iter().any(|x| x.1 == b));
    // Kicked out of the room, not off the server.
    assert_eq!(bob.node.call(ECHO, b"hi", CALL).await.unwrap(), b"hi");
    let (_, b2) = bob.join("lobby").await;
    assert_ne!(b, b2);
    // What was said while bob was out is not repeated to him.
    room_c.send(b"welcome back").await.unwrap();
    bob.until("welcome", |s| s.messages.len() > heard_before)
        .await;
    assert_eq!(bob.seen.messages[heard_before..].len(), 1);
    assert_eq!(bob.seen.messages[heard_before].2, b"welcome back");
}

#[tokio::test]
async fn a_busy_server_application_stalls_neither_voice_nor_order() {
    let ids = friends::<2>();
    let server = Server::start(&ids).await;
    let ann = Client::connect(&server, &ids[0]).await;
    let mut bob = Client::connect(&server, &ids[1]).await;
    let (room_a, a) = ann.join("lobby").await;
    let (_room_b, _) = bob.join("lobby").await;
    server.until("both are in", |h| h.joined == 2).await;
    let voice = talk(room_a.clone(), 75).await;
    // Let the application hear of the stream first.
    tokio::time::sleep(Duration::from_millis(100)).await;

    let stalled = Instant::now();
    server.stall.send(Duration::from_secs(3)).await.unwrap();
    let lines = numbered("ann", 20);
    say(&room_a, &lines).await;
    let answer = tokio::spawn(ann.node.call(ECHO, b"still there?", CALL));
    bob.until("voice during the stall", |s| s.streams_closed == 1)
        .await;
    assert!(stalled.elapsed() < Duration::from_secs(3), "voice waited");
    assert!(bob.seen.heard(a) >= most(75), "{}", bob.seen.heard(a));
    assert!(bob.seen.said_by(a).is_empty(), "the application was busy");
    assert!(!answer.is_finished());
    voice.await.unwrap();

    bob.until("chat after the stall", |s| s.said_by(a).len() == 20)
        .await;
    assert_eq!(bob.seen.said_by(a), lines);
    assert_eq!(answer.await.unwrap().unwrap(), b"still there?");
    // A call whose time runs out while the application is busy.
    server.stall.send(Duration::from_millis(500)).await.unwrap();
    let late = ann.node.call(ECHO, b"", Duration::from_millis(100)).await;
    assert!(matches!(late, Err(CallError::Unknown | CallError::NotRun)));
}

/// A client whose process froze: its socket stays open and says nothing. It takes the
/// idle timeout of the engine to notice, 15 s, so this is the slow test of the file.
#[tokio::test]
async fn a_client_that_vanishes_is_noticed_and_the_rest_go_on() {
    let ids = friends::<2>();
    let server = Server::start(&ids).await;
    let mut ann = Client::connect(&server, &ids[0]).await;
    let (room_a, _) = ann.join("lobby").await;

    let (addr, key, identity) = (server.addr, server.key, ids[1].clone());
    let (joined, member) = tokio::sync::oneshot::channel();
    let (end, ended) = std::sync::mpsc::channel::<()>();
    let ghost = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _held = runtime.block_on(async {
            let node = Node::connect(addr, key, identity, Limits::default())
                .await
                .unwrap();
            let room = node.join("lobby", b"").await.unwrap();
            joined.send(room.me().await.unwrap()).unwrap();
            node
        });
        // From here on nothing runs its task.
        let _ = ended.recv();
    });
    let gone = soon("ghost joins", member).await.unwrap();
    server.until("both are in", |h| h.joined == 2).await;

    let started = Instant::now();
    let patience = Duration::from_secs(19);
    let noticed = timeout(patience, async {
        while lock(&server.host).ended.is_empty() {
            room_a.send(b"anyone?").await.unwrap();
            assert_eq!(ann.node.call(ECHO, b"me", CALL).await.unwrap(), b"me");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    });
    noticed.await.expect("never noticed");
    assert!(started.elapsed() > Duration::from_secs(5), "too hasty");
    assert_eq!(lock(&server.host).ended, [Reason::Lost]);
    ann.until("ann is told", |s| s.left.iter().any(|x| x.1 == gone))
        .await;
    server.until("so is the server", |h| h.left == 1).await;
    drop(end);
    ghost.join().unwrap();
}

#[tokio::test]
async fn voice_runs_on_beside_a_large_state_and_long_messages() {
    const KEYS: u32 = 700;
    // Under 1 MiB in all, so that no member is given up even if it acknowledges none.
    const LONG: usize = 12;
    let ids = friends::<3>();
    let server = Server::start(&ids).await;
    let ann = Client::connect(&server, &ids[0]).await;
    let mut bob = Client::connect(&server, &ids[1]).await;
    let (room_a, a) = ann.join("lobby").await;
    let (_room_b, _) = bob.join("lobby").await;
    server.until("both are in", |h| h.joined == 2).await;
    let room = server.room("lobby");

    let voice = talk(room_a.clone(), 100).await;
    let fill = async {
        for key in 0..KEYS {
            room.set(key, &[key as u8; 1000]).await.unwrap();
        }
    };
    let long = async {
        for _ in 0..LONG {
            room.send(&[5; 60_000]).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    let late = async {
        tokio::time::sleep(Duration::from_millis(400)).await;
        let mut cyd = Client::connect(&server, &ids[2]).await;
        cyd.join("lobby").await;
        cyd.until("the whole state", |s| s.state.len() == KEYS as usize)
            .await;
        cyd
    };
    let listen = bob.until("bob gets it all", |s| {
        s.streams_closed == 1
            && s.state.len() == KEYS as usize
            && s.said_by(MemberId::SERVER).len() == LONG
    });
    let ((), (), cyd, ()) = tokio::join!(fill, long, late, listen);
    voice.await.unwrap();
    assert_eq!(lock(&server.host).ended, []);

    assert!(bob.seen.heard(a) >= most(100), "{}", bob.seen.heard(a));
    let gaps = bob.seen.frames.windows(2).map(|w| w[1].3 - w[0].3);
    let longest = gaps.max().unwrap();
    assert!(longest < Duration::from_millis(500), "stalled {longest:?}");
    assert!(
        bob.seen
            .said_by(MemberId::SERVER)
            .iter()
            .all(|m| m.len() == 60_000)
    );
    assert_eq!(bob.seen.state, cyd.seen.state);
}

#[tokio::test]
async fn two_rooms_share_nothing() {
    let ids = friends::<3>();
    let server = Server::start(&ids).await;
    let mut ann = Client::connect(&server, &ids[0]).await;
    let mut bob = Client::connect(&server, &ids[1]).await;
    let mut eve = Client::connect(&server, &ids[2]).await;
    // Ann is in red, bob in blue, eve in both.
    let (ann_red, a) = ann.join("red").await;
    let (bob_blue, b) = bob.join("blue").await;
    let (eve_red, e_red) = eve.join("red").await;
    let (eve_blue, _) = eve.join("blue").await;
    server.until("all are in", |h| h.joined == 4).await;
    let (red, blue) = (server.room("red"), server.room("blue"));

    let voice = talk(ann_red.clone(), 25).await;
    red.set(1, b"red").await.unwrap();
    blue.set(1, b"blue").await.unwrap();
    blue.set(2, b"only blue").await.unwrap();
    ann_red.send(b"red talk").await.unwrap();
    bob_blue.send(b"blue talk").await.unwrap();
    red.send(b"to red").await.unwrap();
    voice.await.unwrap();

    eve.until("eve hears both", |s| {
        s.streams_closed == 1 && s.state.len() == 3 && s.messages.len() == 3
    })
    .await;
    let (r, u) = (eve_red.id(), eve_blue.id());
    assert_eq!(eve.seen.state[&(r, 1)], b"red");
    assert_eq!(eve.seen.state[&(u, 1)], b"blue");
    assert!(eve.seen.frames.iter().all(|f| (f.0, f.1) == (r, a)));
    assert!(eve.seen.heard(a) >= most(25), "{}", eve.seen.heard(a));
    for (room, _, body) in &eve.seen.messages {
        assert_eq!(*room == r, body != b"blue talk", "{body:?}");
    }

    // Something said last in blue, so that bob has had time to hear what he must not.
    eve_blue.send(b"last").await.unwrap();
    bob.until("bob hears eve", |s| {
        !s.messages.is_empty() && s.state.len() == 2
    })
    .await;
    ann.until("ann hears red", |s| {
        s.said_by(MemberId::SERVER).len() == 1 && s.state.len() == 1
    })
    .await;
    assert_eq!(bob.seen.messages.len(), 1);
    assert_eq!(bob.seen.messages[0].2, b"last");
    assert!(bob.seen.frames.is_empty() && bob.seen.streams_closed == 0);
    assert!(bob.seen.joined.iter().all(|x| x.0 == bob_blue.id()));
    assert!(ann.seen.said_by(b).is_empty() && ann.seen.said_by(e_red).is_empty());
    assert_eq!(ann.seen.state[&(ann_red.id(), 1)], b"red");
    assert_eq!(bob_blue.get(2).await.unwrap().unwrap(), b"only blue");
    assert_eq!(ann_red.get(2).await.unwrap(), None);
}

#[tokio::test]
async fn a_burst_of_long_messages_does_not_end_the_session() {
    let ids = friends::<1>();
    let server = Server::start(&ids).await;
    let mut ann = Client::connect(&server, &ids[0]).await;
    let (_room, _) = ann.join("lobby").await;
    server.until("ann is in", |h| h.joined == 1).await;
    let room = server.room("lobby");
    for _ in 0..8 {
        // Refusing to take more would be fine too, as long as the caller learns it.
        if room.send(&[5; 60_000]).await.is_err() {
            break;
        }
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(lock(&server.host).ended, [], "the session was ended");
    ann.until("all eight", |s| s.messages.len() == 8).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn video_says_what_it_needs_and_both_sides_can_ask_how_things_go() {
    let (ann, ben) = (Identity::generate().unwrap(), Identity::generate().unwrap());
    let server = Server::start(&[ann.clone(), ben.clone()]).await;
    let dial = |who| Node::connect(server.addr, server.key, who, Limits::default());
    let ann = soon("ann", dial(ann)).await.unwrap();
    let mut ben = soon("ben", dial(ben)).await.unwrap();
    let showing = soon("ann joins", ann.join("tv", b"")).await.unwrap();
    let watching = soon("ben joins", ben.join("tv", b"")).await.unwrap();

    let camera = showing.open_stream(StreamKind::Video).await.unwrap();
    assert!(camera.bitrate() >= 100_000);
    for i in 0..10u64 {
        let kind = if i == 0 {
            FrameKind::Key
        } else {
            FrameKind::Delta
        };
        let at = Duration::from_millis(i * 33);
        camera.push_video(at, kind, &[i as u8; 2000]).unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (mut from, mut got) = (None, vec![]);
    soon("ten frames", async {
        while got.len() < 10 {
            if let Event::Stream {
                from: who,
                stream,
                frame,
                ..
            } = ben.next().await.unwrap()
            {
                from = Some((who, stream));
                got.push(frame.data[0]);
            }
        }
    })
    .await;
    assert_eq!(got, (0..10).collect::<Vec<u8>>());

    let (who, stream) = from.unwrap();
    let stats = watching.stream_stats(who, stream).await.unwrap();
    assert_eq!((stats.played, stats.lost, stats.skipped), (10, 0, 0));
    assert!(watching.stream_stats(who, camera.id()).await.is_some());
    // The counters are looked at four times a second.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let quality = soon("quality", ann.server_quality()).await.unwrap();
    assert_eq!(quality.grade, Grade::Good);
    assert!(quality.round_trip > Duration::ZERO);
}
