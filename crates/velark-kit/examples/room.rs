//! Chat, move and talk in one room, from two devices.
//!
//! `room serve [addr] [key-file]`           on one device, by default 0.0.0.0:7000
//! `room join <addr> <server-key> <name>`   on each other device
//! `room selftest`                          all of it in one process, over loopback
//!
//! The server prints its key when it starts. Without a key file the key is new with every
//! start, so clients do not find the server again after a restart. With one, the key is made
//! and stored there on the first start and read from it afterwards. Whoever has that file can
//! pose as the server.
//!
//! A client that loses the server says so, dials again by itself and joins the room again. It
//! asks for its old position and goes on talking if it was. The kit does the dialing and the
//! joining, the rest is up to the application, see `Event::Rejoined` below.
//!
//! In the room, a line is chat. `/move x y` (0 to 100) asks the server to move you,
//! `/who` lists who is there, `/talk` sends 3 s of a generated tone and `/quit` leaves.
//! No audio device is used: nothing is recorded or played. Listeners only print how many
//! frames came in time and how much their delay varied.
//!
//! Anyone who can reach the server and has its key may enter, and the server sees all
//! that is said. There is no end-to-end encryption between members.
use std::{
    collections::{BTreeMap, HashMap},
    error::Error,
    net::SocketAddr,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, task::JoinHandle, time::timeout};
use velark_kit::{
    CallError, Error as NodeError, Event, Identity, JoinError, Limits, MemberId, Node, PeerId,
    PublicKey, Room, StreamError, StreamId, StreamKind, key_from_text, key_to_text,
    stored_identity,
};

type Failure = Box<dyn Error + Send + Sync>;
/// Where lines for the user go.
type Say = Arc<dyn Fn(String) + Send + Sync>;

const ROOM: &str = "demo";
const MOVE: u16 = 1;
/// Refusal codes, of joins and of calls.
const BAD_NAME: u8 = 1;
const NAME_TAKEN: u8 = 2;
/// The code of the kick for a member that has come back as a new one.
const REPLACED: u8 = 3;
const OUTSIDE: u16 = 3;

/// 20 ms of 16-bit mono at 8 kHz.
const SAMPLES: usize = 160;
const FRAME: Duration = Duration::from_millis(20);
const FRAMES: u32 = 150;

fn good_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 32 && !name.chars().any(|c| c.is_control() || c == ' ')
}

/// A position and a name.
fn place(x: i32, y: i32, name: &str) -> Vec<u8> {
    [&x.to_be_bytes()[..], &y.to_be_bytes(), name.as_bytes()].concat()
}

// The state of the room holds one place for every member, under its member id.
fn read_place(value: &[u8]) -> Option<(i32, i32, String)> {
    let (x, rest) = value.split_first_chunk()?;
    let (y, name) = rest.split_first_chunk()?;
    let name = String::from_utf8_lossy(name).into_owned();
    Some((i32::from_be_bytes(*x), i32::from_be_bytes(*y), name))
}

// ---- server ----

struct Guest {
    name: String,
    key: PublicKey,
    room: Room,
    member: MemberId,
}

/// A server that anyone may enter.
async fn listen(addr: SocketAddr, identity: Identity) -> Result<Node, Failure> {
    let mut limits = Limits::default();
    limits.strangers = 32;
    // Everybody may sit behind the same router.
    limits.strangers_per_address = 32;
    Ok(Node::listen(addr, identity, [], limits).await?)
}

async fn serve(mut node: Node, say: Say) -> Result<(), Failure> {
    let mut guests: HashMap<PeerId, Guest> = HashMap::new();
    loop {
        match node.next().await? {
            Event::JoinRequest(ask) => {
                let key = ask.key();
                let name = String::from_utf8_lossy(ask.ticket()).into_owned();
                // A client that lost its session may be back before we have noticed. It
                // has the same key, and its name is still its own.
                let taken = guests.values().any(|g| g.name == name && g.key != key);
                if ask.room() != ROOM || !good_name(&name) || taken {
                    let code = if taken { NAME_TAKEN } else { BAD_NAME };
                    // It may have left already.
                    let _ = ask.refuse(code).await;
                    continue;
                }
                let Ok((room, member)) = ask.accept().await else {
                    continue;
                };
                for old in guests.values().filter(|g| g.name == name) {
                    // Gone already if the session has ended meanwhile.
                    let _ = old.room.kick(old.member, REPLACED).await;
                }
                // The client may be gone again. Then `MemberLeft` follows and tidies up.
                let _ = room.set(member.get(), &place(0, 0, &name)).await;
                say(format!("{name} joined"));
                let guest = Guest {
                    name,
                    key,
                    room,
                    member,
                };
                guests.insert(ask.peer(), guest);
            }
            Event::MemberLeft { peer, .. } => {
                if let Some(guest) = peer.and_then(|p| guests.remove(&p)) {
                    // The state goes with the last member.
                    let _ = guest.room.remove(guest.member.get()).await;
                    say(format!("{} left", guest.name));
                }
            }
            Event::Message { room, from, body } => {
                if let Some(guest) = guests.values().find(|g| g.member == from) {
                    say(format!(
                        "{}: {}",
                        guest.name,
                        String::from_utf8_lossy(&body)
                    ));
                }
                if let Err(e) = room.send_to_others(from, &body).await {
                    say(format!("could not pass that on: {e}"));
                }
            }
            Event::Call(call) => {
                let guest = guests.get(&call.peer());
                let wanted = <[u8; 8]>::try_from(call.body()).ok().map(|b| {
                    let [a, b, c, d, e, f, g, h] = b;
                    (
                        i32::from_be_bytes([a, b, c, d]),
                        i32::from_be_bytes([e, f, g, h]),
                    )
                });
                let inside = |v| (0..=100).contains(&v);
                let done = match (guest, wanted) {
                    (Some(g), Some((x, y))) if call.method() == MOVE && inside(x) && inside(y) => {
                        match g.room.set(g.member.get(), &place(x, y, &g.name)).await {
                            Ok(()) => call.answer(b"").await,
                            Err(_) => call.refuse(OUTSIDE).await,
                        }
                    }
                    _ => call.refuse(OUTSIDE).await,
                };
                // The caller may have given up or left.
                let _ = done;
            }
            _ => {}
        }
    }
}

// ---- client ----

/// What one stream of somebody else has sent so far.
#[derive(Default)]
struct Heard {
    frames: u32,
    /// The highest frame number, to tell how many there were.
    last: u32,
    /// Arrival minus capture time, least and most, in seconds from an unknown zero.
    delay: Option<(f64, f64)>,
}

struct Client {
    room: Room,
    say: Say,
    started: Instant,
    /// Position and name of everyone, by member id.
    places: BTreeMap<u32, (i32, i32, String)>,
    heard: HashMap<(MemberId, StreamId), Heard>,
    talking: Option<JoinHandle<()>>,
    /// When what we are saying ends.
    talk_until: Instant,
    /// The last position that the server gave us on request.
    wanted: Option<(i32, i32)>,
}

impl Client {
    /// The state may still be on its way, so a number has to do sometimes.
    fn name_of(&self, member: MemberId) -> String {
        match self.places.get(&member.get()) {
            Some((_, _, name)) => name.clone(),
            None => format!("member {}", member.get()),
        }
    }

    fn who(&self) -> String {
        let all: Vec<_> = (self.places.values())
            .map(|(x, y, name)| format!("{name} at {x} {y}"))
            .collect();
        all.join(", ")
    }

    async fn event(&mut self, node: &Node, event: Event) -> Result<(), Failure> {
        match event {
            Event::Message { from, body, .. } => {
                let text = String::from_utf8_lossy(&body);
                (self.say)(format!("{}: {text}", self.name_of(from)));
            }
            Event::State { key, value, .. } => match value.as_deref().and_then(read_place) {
                Some((x, y, name)) => {
                    (self.say)(format!("* {name} is at {x} {y}"));
                    self.places.insert(key, (x, y, name));
                }
                None => {
                    if let Some((_, _, name)) = self.places.remove(&key) {
                        (self.say)(format!("* {name} is gone"));
                    }
                }
            },
            Event::Stream {
                from,
                stream,
                frame,
                ..
            } => {
                let delay = self.started.elapsed().as_secs_f64() - frame.captured_at.as_secs_f64();
                let heard = self.heard.entry((from, stream)).or_default();
                heard.frames += 1;
                heard.last = heard.last.max(frame.number);
                let (least, most) = heard.delay.unwrap_or((delay, delay));
                heard.delay = Some((least.min(delay), most.max(delay)));
            }
            Event::StreamClosed { from, stream, .. } => {
                let heard = self.heard.remove(&(from, stream)).unwrap_or_default();
                let name = self.name_of(from);
                let spread = heard.delay.map_or(0.0, |(least, most)| most - least);
                (self.say)(format!(
                    "* voice of {name}: {} of {} frames came in time, delay spread {:.0} ms",
                    heard.frames,
                    heard.last + 1,
                    spread * 1000.0
                ));
            }
            Event::Removed { code, .. } => (self.say)(format!("* put out, code {code}")),
            // The kit dials again by itself. Until `Rejoined`, the old `Room` fails.
            Event::Disconnected {
                reason,
                reconnecting,
                ..
            } => {
                let next = if reconnecting { ", dialing again" } else { "" };
                (self.say)(format!("* lost the server: {reason:?}{next}"));
                // Its stream is closed for good.
                if let Some(talking) = self.talking.take() {
                    talking.abort();
                }
            }
            // We are in again, as a new member of what may be a new server.
            Event::Rejoined { room, .. } => {
                self.room = room;
                (self.say)("* back in the room".into());
                if let Some((x, y)) = self.wanted {
                    self.move_to(node, x, y).await;
                }
                let left = self.talk_until.saturating_duration_since(Instant::now());
                let frames = (left.as_millis() / FRAME.as_millis()) as u32;
                if frames > 0 {
                    self.talk(frames).await;
                }
            }
            // All `State` events that tell what changed while we were away came before.
            Event::Resynced { .. } => (self.say)(format!("* up to date again: {}", self.who())),
            Event::RejoinFailed { error, .. } => {
                return Err(format!("not let back in: {error}").into());
            }
            _ => {}
        }
        Ok(())
    }

    async fn move_to(&mut self, node: &Node, x: i32, y: i32) {
        let body = [x.to_be_bytes(), y.to_be_bytes()].concat();
        match node.call(MOVE, &body, Duration::from_secs(2)).await {
            Ok(_) => {
                self.wanted = Some((x, y));
                (self.say)("* moved".into());
            }
            Err(CallError::Refused(_)) => (self.say)("* the server refused that move".into()),
            Err(e) => (self.say)(format!("* move: {e}")),
        }
    }

    /// Returns false to leave.
    async fn line(&mut self, node: &Node, line: &str) -> bool {
        let mut words = line.split_whitespace();
        match words.next() {
            None => {}
            Some("/quit") => return false,
            Some("/who") => (self.say)(format!("* here: {}", self.who())),
            Some("/move") => {
                let mut number = || words.next().and_then(|w| w.parse::<i32>().ok());
                let (Some(x), Some(y)) = (number(), number()) else {
                    (self.say)("* use /move x y".into());
                    return true;
                };
                self.move_to(node, x, y).await;
            }
            Some("/talk") => self.talk(FRAMES).await,
            Some(word) if word.starts_with('/') => {
                (self.say)("* commands: /move x y, /who, /talk, /quit".into());
            }
            Some(_) => {
                if let Err(e) = self.room.send(line.as_bytes()).await {
                    (self.say)(format!("* not sent: {e}"));
                }
            }
        }
        true
    }

    /// Send the tone from a task of its own, so that we still hear the others.
    async fn talk(&mut self, frames: u32) {
        if self.talking.as_ref().is_some_and(|t| !t.is_finished()) {
            (self.say)("* you are talking already".into());
            return;
        }
        let stream = match self.room.open_stream(StreamKind::Voice).await {
            Ok(stream) => stream,
            Err(e) => return (self.say)(format!("* cannot talk: {e}")),
        };
        self.talk_until = Instant::now() + FRAME * frames;
        (self.say)(format!("* talking for {frames} frames"));
        let say = self.say.clone();
        self.talking = Some(tokio::spawn(async move {
            let mut beat = tokio::time::interval(FRAME);
            let start = Instant::now();
            let mut dropped = 0;
            for n in 0..frames {
                beat.tick().await;
                let tone: Vec<u8> = (0..SAMPLES)
                    .flat_map(|i| {
                        let t = (n as usize * SAMPLES + i) as f32 / 8000.0;
                        let sample = (t * 440.0 * std::f32::consts::TAU).sin() * 8000.0;
                        (sample as i16).to_le_bytes()
                    })
                    .collect();
                match stream.push(start.elapsed(), &tone) {
                    Ok(()) => {}
                    // The session has ended. `Rejoined` opens a new stream.
                    Err(StreamError::Closed) => return,
                    Err(_) => dropped += 1,
                }
            }
            say(format!("* done talking, {dropped} frames not sent"));
        }));
    }
}

async fn join(
    addr: SocketAddr,
    key: PublicKey,
    identity: Identity,
    name: &str,
    mut lines: mpsc::Receiver<String>,
    say: Say,
) -> Result<(), Failure> {
    let mut node = Node::connect(addr, key, identity, Limits::default()).await?;
    let room = match node.join(ROOM, name.as_bytes()).await {
        Ok(room) => room,
        Err(JoinError::Refused(NAME_TAKEN)) => return Err("that name is taken".into()),
        Err(JoinError::Refused(BAD_NAME)) => return Err("the server refused that name".into()),
        Err(e) => return Err(e.into()),
    };
    say(format!("* you are in the room as {name}"));
    let mut client = Client {
        room,
        say,
        started: Instant::now(),
        places: BTreeMap::new(),
        heard: HashMap::new(),
        talking: None,
        talk_until: Instant::now(),
        wanted: None,
    };
    loop {
        tokio::select! {
            line = lines.recv() => match line {
                Some(line) if client.line(&node, &line).await => {}
                // `/quit` or the end of the input.
                _ => break,
            },
            event = node.next() => match event {
                Ok(event) => client.event(&node, event).await?,
                // It does not dial again: the server ended it on purpose, or has not
                // answered for `Limits::reconnect`.
                Err(NodeError::Ended(reason)) => {
                    return Err(format!("the session is over: {reason:?}").into());
                }
                Err(e) => return Err(e.into()),
            },
        }
    }
    // Finish the sentence before leaving.
    if let Some(talking) = client.talking.take() {
        talking.await?;
    }
    node.close().await;
    Ok(())
}

// ---- self test ----

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<String>>>);
impl Log {
    fn say(&self) -> Say {
        let log = self.0.clone();
        Arc::new(move |line| log.lock().unwrap_or_else(|e| e.into_inner()).push(line))
    }
    fn find(&self, what: &str, skip: usize) -> Option<String> {
        let log = self.0.lock().unwrap_or_else(|e| e.into_inner());
        log.iter()
            .filter(|line| line.contains(what))
            .nth(skip)
            .cloned()
    }
    fn clear(&self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
    async fn wait(&self, what: &str) -> Result<String, Failure> {
        self.wait_for(what, 0).await
    }
    /// The line with `what` that follows `skip` others with it.
    async fn wait_for(&self, what: &str, skip: usize) -> Result<String, Failure> {
        let found = async {
            loop {
                if let Some(line) = self.find(what, skip) {
                    return line;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let found = timeout(Duration::from_secs(5), found).await;
        found.map_err(|_| format!("never saw {what:?}").into())
    }
}

struct User {
    log: Log,
    lines: mpsc::Sender<String>,
    task: JoinHandle<Result<(), Failure>>,
}
impl User {
    async fn enter(
        addr: SocketAddr,
        key: PublicKey,
        identity: Identity,
        name: &'static str,
    ) -> Result<Self, Failure> {
        let log = Log::default();
        let (lines, typed) = mpsc::channel(8);
        let say = log.say();
        let task = tokio::spawn(join(addr, key, identity, name, typed, say));
        log.wait("you are in the room").await?;
        Ok(Self { log, lines, task })
    }
    async fn types(&self, line: &str) -> Result<(), Failure> {
        Ok(self.lines.send(line.into()).await?)
    }
    async fn quit(self) -> Result<(), Failure> {
        self.types("/quit").await?;
        self.task.await?
    }
}

/// How many frames a listener says it got.
fn frames_in(line: &str) -> u32 {
    let number = line.split(": ").nth(1).and_then(|r| r.split(' ').next());
    number.and_then(|n| n.parse().ok()).unwrap_or(0)
}

async fn selftest() -> Result<(), Failure> {
    let identity = Identity::generate()?;
    let key = identity.public();
    let node = listen("127.0.0.1:0".parse()?, identity.clone()).await?;
    let addr = node.local_addr();
    let server = tokio::spawn(serve(node, Log::default().say()));

    let cyds = Identity::generate()?;
    let ann = User::enter(addr, key, Identity::generate()?, "ann").await?;
    let bob = User::enter(addr, key, Identity::generate()?, "bob").await?;
    let cyd = User::enter(addr, key, cyds.clone(), "cyd").await?;
    let (_nobody, typed) = mpsc::channel(1);
    let other = Identity::generate()?;
    let twin = join(addr, key, other, "ann", typed, Log::default().say()).await;
    if twin.is_ok() {
        return Err("two got the same name".into());
    }
    println!("joined: three, and a second ann was refused");

    // Names come with the state, which chat does not wait for.
    for user in [&bob, &cyd] {
        user.log.wait("ann is at 0 0").await?;
    }
    ann.types("hello").await?;
    ann.types("again").await?;
    for user in [&bob, &cyd] {
        user.log.wait("ann: hello").await?;
        user.log.wait("ann: again").await?;
    }
    println!("chat: reached both others");

    bob.types("/move 3 4").await?;
    bob.types("/move 500 0").await?;
    bob.log.wait("refused that move").await?;
    for user in [&ann, &bob, &cyd] {
        user.log.wait("bob is at 3 4").await?;
    }
    cyd.types("/who").await?;
    let who = cyd.log.wait("* here:").await?;
    if !who.contains("ann at 0 0") || !who.contains("bob at 3 4") || !who.contains("cyd at 0 0") {
        return Err(format!("wrong: {who}").into());
    }
    println!("move: {who}");

    // The server stops while ann is talking, and starts again on the same port.
    ann.types("/talk").await?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    for user in [&ann, &bob, &cyd] {
        user.log.clear();
    }
    server.abort();
    let _ = server.await;
    // The port is free once the old node has said its goodbyes.
    let node = loop {
        match listen(addr, identity.clone()).await {
            Ok(node) => break node,
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    };
    let server = tokio::spawn(serve(node, Log::default().say()));
    for user in [&ann, &bob, &cyd] {
        user.log.wait("lost the server").await?;
        user.log.wait("back in the room").await?;
        user.log.wait("up to date again").await?;
    }
    println!("restart: all three lost the server, came back and caught up");
    for user in [&ann, &bob, &cyd] {
        // The others may have come back after us, so ask until all are there.
        let all = ["ann at 0 0", "bob at 3 4", "cyd at 0 0"];
        for asked in 0.. {
            user.types("/who").await?;
            let who = user.log.wait_for("* here:", asked).await?;
            if all.iter().all(|one| who.contains(one)) && who.matches(" at ").count() == 3 {
                break;
            }
            if asked == 100 {
                return Err(format!("wrong after the restart: {who}").into());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    println!("state: everybody sees bob at 3 4 again");
    for user in [&bob, &cyd] {
        // The stream that was cut, and the one that ann opened again.
        for part in 0..2 {
            let line = user.log.wait_for("voice of ann", part).await?;
            // A busy machine may make some late.
            if frames_in(&line) < 20 {
                return Err(format!("too little voice: {line}").into());
            }
            println!("{line}");
        }
    }

    // A client that is back before the server has noticed it was gone.
    let again = User::enter(addr, key, cyds, "cyd").await?;
    cyd.log.wait("put out").await?;
    cyd.quit().await?;
    again.quit().await?;
    ann.log.wait("cyd is gone").await?;
    bob.log.wait("cyd is gone").await?;
    println!("leave: a new cyd replaced the old one, and the others saw it go");

    ann.quit().await?;
    bob.quit().await?;
    server.abort();
    Ok(())
}

const HELP: &str = "\
room serve [addr] [key-file]           (default 0.0.0.0:7000)
room join <addr> <server-key> <name>
room selftest
In the room a line is chat. /move x y (0 to 100), /who, /talk, /quit.
/talk sends 3 s of a generated tone. No audio device is used: listeners only print how
many frames came in time and how much their delay varied.
With a key file the server keeps its key, so clients find it again after a restart. It is
made on the first start. Whoever has that file can pose as the server: keep it secret. On
Unix only you can read it, elsewhere it has the permissions of its folder.";

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Failure> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let print: Say = Arc::new(|line| println!("{line}"));
    match args[..] {
        ["serve"] | ["serve", _] | ["serve", _, _] => {
            let addr = args.get(1).copied().unwrap_or("0.0.0.0:7000");
            let identity = match args.get(2) {
                Some(path) => {
                    stored_identity(Path::new(path)).map_err(|e| format!("{path}: {e}"))?
                }
                None => Identity::generate()?,
            };
            let key = identity.public();
            let node = listen(addr.parse()?, identity).await?;
            println!("listening on {}", node.local_addr());
            println!("server key {}", key_to_text(&key));
            serve(node, print).await
        }
        ["join", addr, key, name] => {
            let key = key_from_text(key).ok_or("a server key is 64 hex digits")?;
            if !good_name(name) {
                return Err("a name is 1 to 32 bytes without spaces".into());
            }
            let (typed, lines) = mpsc::channel(8);
            // Reading blocks, so it gets a thread of its own.
            std::thread::spawn(move || {
                for line in std::io::stdin().lines() {
                    if line.map_or(true, |line| typed.blocking_send(line).is_err()) {
                        break;
                    }
                }
            });
            let identity = Identity::generate()?;
            join(addr.parse()?, key, identity, name, lines, print).await
        }
        ["selftest"] => {
            let done = timeout(Duration::from_secs(9), selftest()).await;
            done.map_err(|_| "took more than 9 s")??;
            println!("selftest passed");
            Ok(())
        }
        _ => {
            println!("{HELP}");
            Ok(())
        }
    }
}
