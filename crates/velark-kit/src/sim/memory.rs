//! What a server of the kit holds on the heap, for each session and after sessions have
//! gone. The table takes about a minute in a release build:
//!
//! `cargo test --release -p velark-kit --lib memory_table -- --ignored --nocapture`
use super::*;
use crate::{
    Room, StreamKind, calls,
    handle::{Command, Handle},
    pipes::{self, PipeReader, PipeWriter},
    rooms,
    wire::Channel,
};
use std::{
    cell::RefCell,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll, Waker},
};
use tokio::sync::mpsc;
use velark_sys::heap::heap;

const STEP: Duration = Duration::from_millis(5);
/// Members of each room.
const ROOM: usize = 8;
/// What every session has under way in each direction, in a pipe.
const TRANSFER: usize = 64 * 1024;

/// Where the server is left to be measured.
#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Phase {
    /// Connected and nothing else.
    Connected,
    /// In a room.
    Joined,
    /// Has sent a message and a call, has a voice stream and a few values of state.
    Used,
    /// A pipe each way with data under way.
    Busy,
    /// The same once all has arrived, and the pipes are open but quiet.
    Quiet,
    /// Every client has left.
    Left,
}

type Job = Pin<Box<dyn Future<Output = ()>>>;
/// What the application of the server keeps.
#[derive(Default)]
struct Server {
    rooms: Vec<Room>,
    unanswered: Vec<Event>,
    unread: Vec<PipeReader>,
    writers: Vec<PipeWriter>,
}
struct Rig {
    w: World,
    handles: Vec<Handle>,
    commands: Vec<mpsc::Receiver<Command>>,
    jobs: Vec<Job>,
    server: Rc<RefCell<Server>>,
    /// The application of the server answers no call or join, and reads no pipe.
    deaf: bool,
    /// The room of each client, the pipes that clients write, and how many are connected.
    rooms: Rc<RefCell<Vec<Option<Room>>>>,
    writers: Rc<RefCell<Vec<PipeWriter>>>,
    connected: usize,
}

impl Rig {
    fn new(clients: usize) -> Self {
        let mut w = World::new(1, clients, Link::good());
        let mut config = w.configs[0].clone();
        config.max_sessions = clients.max(1);
        config.max_half_open = 256;
        config.handshakes_per_second = 100_000;
        config.quick_handshakes_per_second = 100_000;
        w.nodes[0].end = Endpoint::new(w.now, config).unwrap();
        let (handles, commands) = (0..=clients).map(|_| Handle::new()).unzip();
        Self {
            w,
            handles,
            commands,
            jobs: vec![],
            server: Rc::default(),
            deaf: false,
            rooms: Rc::new(RefCell::new(vec![None; clients + 1])),
            writers: Rc::default(),
            connected: 0,
        }
    }
    fn job(&mut self, job: impl Future<Output = ()> + 'static) {
        self.jobs.push(Box::pin(job));
    }
    fn step(&mut self) {
        self.w.now += STEP;
        while let Some(e) = self.w.wire.first_entry()
            && e.key().0 <= self.w.now
        {
            let (i, from, mut data) = e.remove();
            self.w.arrive(i, from, &mut data);
        }
        for i in 0..self.w.nodes.len() {
            self.w.serve(i);
        }
        self.applications();
    }
    /// Let the applications and their nodes do what can be done now.
    fn applications(&mut self) {
        loop {
            let mut busy = false;
            for i in 0..self.w.nodes.len() {
                for mut event in std::mem::take(&mut self.w.nodes[i].events) {
                    event.attach(&self.handles[i]);
                    match event {
                        Event::JoinRequest(_) | Event::Call(_) if i == 0 && self.deaf => {
                            self.server.borrow_mut().unanswered.push(event);
                        }
                        Event::Pipe(offer) if i == 0 && self.deaf => {
                            let reader = offer.accept().unwrap();
                            self.server.borrow_mut().unread.push(reader);
                        }
                        Event::Connected { .. } if i > 0 => self.connected += 1,
                        Event::JoinRequest(ask) => {
                            let server = self.server.clone();
                            self.job(async move {
                                let room = ask.accept().await.unwrap();
                                let mut server = server.borrow_mut();
                                if server.rooms.iter().all(|r| r.id() != room.id()) {
                                    server.rooms.push(room);
                                }
                            });
                        }
                        Event::Call(call) => self.job(async move {
                            call.answer(&[2; 100]).await.unwrap();
                        }),
                        // Both sides read all that comes.
                        Event::Pipe(offer) => {
                            let mut reader = offer.accept().unwrap();
                            self.job(async move { while let Ok(Some(_)) = reader.read().await {} });
                        }
                        _ => {}
                    }
                }
            }
            self.jobs.retain_mut(|job| {
                let mut cx = Context::from_waker(Waker::noop());
                let pending = matches!(job.as_mut().poll(&mut cx), Poll::Pending);
                busy |= !pending;
                pending
            });
            for (i, commands) in self.commands.iter_mut().enumerate() {
                let mut any = false;
                while let Ok(command) = commands.try_recv() {
                    command(&mut self.w.nodes[i].hub);
                    any = true;
                }
                if any {
                    self.w.serve(i);
                    busy = true;
                }
            }
            if !busy {
                return;
            }
        }
    }
    fn run(&mut self, time: Duration) {
        let end = self.w.now + time;
        while self.w.now < end {
            self.step();
        }
    }

    /// Run the clients of a server up to `until`.
    fn until(clients: usize, until: Phase) -> Self {
        let mut rig = Self::new(clients);
        for i in 1..=clients {
            rig.w.dial(i);
            if i % 100 == 0 {
                rig.run(Duration::from_millis(100));
            }
        }
        rig.run(Duration::from_secs(1));
        assert_eq!(rig.connected, clients);
        if until == Phase::Connected {
            return rig;
        }
        for i in 1..=clients {
            let (handle, mine) = (rig.handles[i].clone(), rig.rooms.clone());
            rig.job(async move {
                let name = format!("room {}", (i - 1) / ROOM);
                let room = rooms::join(&handle, &name, b"ticket").await.unwrap();
                mine.borrow_mut()[i] = Some(room);
            });
        }
        rig.run(Duration::from_secs(1));
        let joined = rig.rooms.borrow().iter().flatten().count();
        assert_eq!(joined, clients);
        if until == Phase::Joined {
            return rig;
        }
        rig.used(clients);
        if until == Phase::Used {
            return rig;
        }
        rig.transfer(clients);
        if until == Phase::Busy {
            return rig;
        }
        rig.run(Duration::from_secs(3));
        if until == Phase::Quiet {
            return rig;
        }
        for node in &mut rig.w.nodes[1..] {
            node.hub.disconnect_all();
        }
        // The applications let go of their pipes, as they would when a write fails.
        rig.server.borrow_mut().writers.clear();
        rig.writers.borrow_mut().clear();
        rig.run(Duration::from_secs(20));
        assert_eq!(rig.w.nodes[0].hub.sessions(), 0);
        rig
    }
    fn used(&mut self, clients: usize) {
        let server = self.server.clone();
        self.job(async move {
            let rooms = server.borrow().rooms.clone();
            for room in rooms {
                for key in 0..4 {
                    room.set(key, &[3; 100]).await.unwrap();
                }
            }
        });
        for i in 1..=clients {
            let (handle, room) = (self.handles[i].clone(), self.rooms.borrow()[i].clone());
            let room = room.unwrap();
            self.job(async move {
                room.send(&[1; 100]).await.unwrap();
                let mic = room.open_stream(StreamKind::Voice).await.unwrap();
                for _ in 0..10 {
                    mic.push(Duration::ZERO, &[1; 100]).unwrap();
                }
                // Dropping it would close it.
                std::mem::forget(mic);
                let within = Duration::from_secs(3600);
                let answer = calls::call(handle, None, 1, &[1; 100], within).await;
                assert!(answer.is_ok(), "{answer:?}");
            });
        }
        self.run(Duration::from_secs(2));
        assert!(self.jobs.is_empty(), "{} jobs", self.jobs.len());
    }
    /// Stops while both pipes of every client still have their data on the way.
    fn transfer(&mut self, clients: usize) {
        let peers: Vec<_> = self.w.nodes[0].hub.peers();
        assert_eq!(peers.len(), clients);
        for peer in peers {
            let (handle, server) = (self.handles[0].clone(), self.server.clone());
            self.job(async move {
                let mut pipe = pipes::open(handle, Some(peer), b"down").await.unwrap();
                pipe.write(&[4; TRANSFER]).await.unwrap();
                server.borrow_mut().writers.push(pipe);
            });
        }
        for i in 1..=clients {
            let (handle, mine) = (self.handles[i].clone(), self.writers.clone());
            self.job(async move {
                let mut pipe = pipes::open(handle, None, b"up").await.unwrap();
                pipe.write(&[5; TRANSFER]).await.unwrap();
                mine.borrow_mut().push(pipe);
            });
        }
        // Long enough for the data to be taken over, too short for a round trip.
        self.applications();
        for _ in 0..5 {
            self.step();
        }
    }

    /// Bytes that go when the server and what its application holds are dropped.
    fn held(mut self) -> isize {
        let mut server = self.w.nodes.remove(0);
        let now = self.w.now;
        server
            .hub
            .with(now, |parts, _, _| parts.rooms.forget_moves());
        let (handle, commands) = (self.handles.remove(0), self.commands.remove(0));
        // Theirs hold the server's state, which must go with it.
        self.jobs.clear();
        let before = heap().bytes;
        drop((server, self.server, handle, commands));
        before - heap().bytes
    }
}

fn held(clients: usize, phase: Phase) -> isize {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let _guard = runtime.enter();
    Rig::until(clients, phase).held()
}

#[test]
#[ignore = "takes a minute in a release build"]
fn memory_table() {
    println!("Bytes for each session on the server of velark-kit, rooms of {ROOM}");
    println!("sessions  connected  in a room    used    busy  quiet  all gone, in all");
    let empty = held(0, Phase::Connected);
    println!("A server without sessions: {empty}");
    for clients in [1, 100, 1000, 5000] {
        use Phase::*;
        let of = |phase| (held(clients, phase) - empty) / clients as isize;
        let row = [Connected, Joined, Used, Busy, Quiet].map(of);
        let left = held(clients, Left) - empty;
        println!(
            "{clients:>8} {:>10} {:>10} {:>7} {:>7} {:>6} {left:>17}",
            row[0], row[1], row[2], row[3], row[4]
        );
    }
}

#[test]
fn a_member_costs_little_and_leaves_little() {
    let empty = held(0, Phase::Connected);
    let of = |phase| (held(16, phase) - empty) / 16;
    let connected = of(Phase::Connected);
    assert!(connected < 64 * 1024, "{connected}");
    let used = of(Phase::Used);
    assert!(used < connected + 64 * 1024, "{used}");
    let busy = of(Phase::Busy);
    assert!(busy < used + 6 * TRANSFER as isize, "{busy}");
    let left = held(16, Phase::Left) - empty;
    // What is left are queues and tables that keep the size of their largest burst.
    assert!(left < 160 * 1024, "{left}");
}

/// A server with `clients` in rooms, of which all leave and come back `rounds` times: half
/// vanish without a word and are joined again by the kit, half say goodbye and are
/// replaced. Returns what the server then holds.
fn churned(clients: usize, rounds: usize) -> isize {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let _guard = runtime.enter();
    let mut rig = Rig::until(clients, Phase::Joined);
    for round in 0..rounds {
        for i in 1..=clients {
            if (i + round) % 2 == 0 {
                rig.w.lose(i);
            } else {
                rig.w.nodes[i].hub.disconnect_all();
            }
        }
        // Past the idle timeout, so that the server has noticed who vanished.
        rig.run(Duration::from_secs(20));
        for i in (1..=clients).filter(|i| (i + round) % 2 == 1) {
            rig.w.nodes[i].hub = Hub::new(Role::Client, &Limits::default());
            rig.w.dial(i);
            rig.run(Duration::from_millis(500));
            let (handle, mine) = (rig.handles[i].clone(), rig.rooms.clone());
            rig.job(async move {
                let name = format!("room {}", (i - 1) / ROOM);
                let room = rooms::join(&handle, &name, b"ticket").await.unwrap();
                mine.borrow_mut()[i] = Some(room);
            });
        }
        rig.run(Duration::from_secs(2));
        assert_eq!(rig.w.nodes[0].hub.sessions(), clients);
        assert!(rig.jobs.is_empty(), "{} jobs", rig.jobs.len());
        let now = rig.w.now;
        let server = &mut rig.w.nodes[0].hub;
        server.with(now, |parts, _, _| parts.rooms.forget_moves());
        // The server's `Room`s of rooms that emptied in between are of no use any more.
        rig.server.borrow_mut().rooms.clear();
    }
    rig.held()
}

type Attack = fn(&mut Rig);

/// What one client can do to a server whose application is slow or gone. Returns what the
/// server holds for it beyond an idle session.
fn attacked(attack: impl FnOnce(&mut Rig)) -> isize {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let _guard = runtime.enter();
    let idle = Rig::until(1, Phase::Connected).held();
    let mut rig = Rig::until(1, Phase::Connected);
    rig.deaf = true;
    attack(&mut rig);
    assert_eq!(rig.w.nodes[0].hub.sessions(), 1, "cut off");
    rig.held() - idle
}

/// Writes into as many pipes as run at once, and into none does the server's application
/// look.
fn unread_pipes(rig: &mut Rig) {
    for _ in 0..4 {
        let (handle, mine) = (rig.handles[1].clone(), rig.writers.clone());
        rig.job(async move {
            let mut pipe = pipes::open(handle, None, &[b'x'; 1024]).await.unwrap();
            // Never ends: the window is all that the other side takes.
            let _ = pipe.write(&[5; 4 << 20]).await;
            mine.borrow_mut().push(pipe);
        });
    }
    rig.run(Duration::from_secs(10));
}
fn unanswered_calls(rig: &mut Rig) {
    for _ in 0..64 {
        let handle = rig.handles[1].clone();
        rig.job(async move {
            let within = Duration::from_secs(3600);
            let _ = calls::call(handle, None, 1, &[1; calls::MAX_CALL_BODY], within).await;
        });
        rig.run(Duration::from_millis(100));
    }
    rig.run(Duration::from_secs(5));
}
/// A join with the longest name and ticket, again and again.
fn unanswered_joins(rig: &mut Rig) {
    rig.w.nodes[1].hub.stop_listening();
    for request in 0..1000u32 {
        let mut join = vec![0x10];
        join.extend(request.to_be_bytes());
        join.push(64);
        join.extend([b'r'; 64]);
        join.extend(1024u16.to_be_bytes());
        join.extend([7; 1024]);
        rig.w.nodes[1].hub.inject(Channel::Control, &join);
        if request % 20 == 19 {
            rig.run(Duration::from_millis(100));
        }
    }
    rig.run(Duration::from_secs(1));
}
/// A whole window of one pipe, a byte at a time.
fn pipe_of_single_bytes(rig: &mut Rig) {
    rig.w.nodes[1].hub.stop_listening();
    let message = |kind: u8, body: &[u8]| [&[kind, 0, 0, 0, 0], body].concat();
    let hub = &mut rig.w.nodes[1].hub;
    hub.inject(Channel::Pipes, &message(0x50, b""));
    let window = 640 * 1024;
    for sent in 1..=window {
        rig.w.nodes[1]
            .hub
            .inject(Channel::Pipes, &message(0x51, b"x"));
        if sent % 256 == 0 {
            rig.run(Duration::from_millis(40));
        }
    }
    rig.run(Duration::from_secs(1));
}

#[test]
#[ignore = "takes a minute in a release build"]
fn churn_and_attack_table() {
    println!("16 clients, all of which leave and come back in every round");
    println!("rounds  sessions so far  held by the server");
    for rounds in [0, 1, 4, 16, 64, 256, 512] {
        let held = churned(16, rounds);
        println!("{rounds:>6} {:>16} {held:>19}", 16 * (rounds + 1));
    }
    println!("\nOne client against a server whose application does not look");
    let rows: [(&str, Attack, usize); 4] = [
        ("4 pipes never read", unread_pipes, 4 * 640 * 1024),
        ("64 calls never answered", unanswered_calls, 64 * 60_000),
        ("joins never answered", unanswered_joins, 8 * 1100),
        ("a pipe of single bytes", pipe_of_single_bytes, 640 * 1024),
    ];
    for (name, attack, promised) in rows {
        println!("{:>9} of {promised:>8} promised  {name}", attacked(attack));
    }
}

#[test]
fn memory_returns_when_members_leave_and_come_back() {
    let (few, many) = (churned(4, 2), churned(4, 8));
    // Some queues and tables keep the size of the largest burst. Nothing grows with rounds.
    assert!(many < few + 64 * 1024, "{few} {many}");
}

#[test]
fn one_client_cannot_make_the_server_hold_much() {
    for (attack, promised) in [
        (unread_pipes as Attack, 4 * 640 * 1024),
        (unanswered_calls, 64 * 60_000),
    ] {
        let held = attacked(attack);
        // Buffers of the engine come on top.
        assert!(held < 2 * promised, "{held} of {promised}");
    }
    let held = attacked(unanswered_joins);
    assert!(held < 512 * 1024, "{held}");
}
