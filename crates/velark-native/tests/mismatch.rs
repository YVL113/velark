//! Two sides whose channels are not the same, over real sockets.
use std::{
    thread,
    time::{Duration, Instant},
};
use velark_native::{ChannelConfig as Channel, CloseReason, Config, Event, Identity, net::Socket};

const WAIT: Duration = Duration::from_millis(5);
/// Far less than the idle timeout of 15 s.
const SOON: Duration = Duration::from_secs(5);

/// What one side received on channel 1, and why its session ended.
type Outcome = (Vec<usize>, Option<CloseReason>);

/// Polls until the session ends, or until `enough` messages have come and a while passed.
fn watch(mut socket: Socket, enough: usize) -> Outcome {
    let (mut sizes, mut end) = (vec![], None);
    let (from, mut done) = (Instant::now(), None);
    while end.is_none()
        && from.elapsed() < SOON
        && done.is_none_or(|at: Instant| at.elapsed() < Duration::from_millis(300))
    {
        let on_event = |e: Event<'_>| match e {
            Event::Message { payload, .. } => sizes.push(payload.len()),
            Event::Closed { reason, .. } => end = Some(reason),
            Event::Connected { .. } => {}
        };
        socket.poll(WAIT, on_event).unwrap();
        if sizes.len() >= enough {
            done.get_or_insert_with(Instant::now);
        }
    }
    (sizes, end)
}
/// A client sends messages of these sizes on channel 1. Returns the outcome of both sides.
fn play(ours: Channel, theirs: Channel, sizes: &[usize]) -> (Outcome, Outcome) {
    let any = "127.0.0.1:0".parse().unwrap();
    let (c, s) = (Identity::generate().unwrap(), Identity::generate().unwrap());
    let key = s.public();
    let config = Config::new(s, vec![theirs]).allow(c.public());
    let server = Socket::listen(any, config).unwrap();
    let to = server.local_addr().unwrap();
    let enough = sizes.len();
    let server = thread::spawn(move || watch(server, enough));
    let config = Config::new(c, vec![ours]);
    let (mut client, id) = Socket::connect(any, to, key, config).unwrap();
    for size in sizes {
        client.send(id, 1, &vec![1; *size]).unwrap();
    }
    // It receives no messages itself, so it waits for the end or for a second.
    let from = Instant::now();
    let mut end = None;
    while end.is_none() && from.elapsed() < Duration::from_secs(1) {
        let on_event = |e: Event<'_>| match e {
            Event::Closed { reason, .. } => end = Some(reason),
            e => panic!("{e:?}"),
        };
        client.poll(WAIT, on_event).unwrap();
    }
    ((vec![], end), server.join().unwrap())
}

#[test]
fn both_sides_learn_at_once_that_their_channels_differ() {
    let (loose, latest, reliable) = (
        Channel::unordered(1),
        Channel::latest(1),
        Channel::reliable(1),
    );
    let free = reliable.clone().ordered(false);
    let cases = [
        ("undeclared", reliable.clone(), Channel::reliable(9)),
        ("unordered to latest", loose.clone(), latest.clone()),
        ("unordered to reliable", loose.clone(), reliable.clone()),
        ("latest to unordered", latest.clone(), loose.clone()),
        ("latest to reliable", latest.clone(), reliable.clone()),
        ("reliable to unordered", reliable.clone(), loose.clone()),
        ("reliable to latest", reliable.clone(), latest.clone()),
        ("in order to any order", reliable.clone(), free.clone()),
        ("any order to in order", free.clone(), reliable.clone()),
    ];
    // Too large in one packet, and in several.
    let larger = [loose, latest, reliable, free].map(|c| {
        let small = c.clone().max_message(100);
        [(c.clone(), small.clone(), 900), (c, small, 9000)]
    });
    thread::scope(|s| {
        for (name, ours, theirs) in cases {
            s.spawn(move || check(name, ours, theirs, &[40]));
        }
        for (ours, theirs, size) in larger.into_iter().flatten() {
            let name = format!("{:?} of {size} bytes to 100", ours.mode);
            s.spawn(move || check(&name, ours, theirs, &[size]));
        }
    });
}
fn check(name: &str, ours: Channel, theirs: Channel, sizes: &[usize]) {
    let ((_, client), (got, server)) = play(ours, theirs, sizes);
    assert!(got.is_empty(), "{name}: delivered {got:?}");
    assert_eq!(server, Some(CloseReason::Protocol), "{name}");
    let told = CloseReason::Peer(CloseReason::VIOLATION);
    assert_eq!(client, Some(told), "{name}");
}

/// What only concerns one side may differ.
#[test]
fn local_settings_need_not_agree() {
    let (loose, reliable) = (Channel::unordered(1), Channel::reliable(1));
    let age = Duration::from_secs(5);
    let cases = [
        (loose.clone().repair(false), loose.clone()),
        (loose.clone(), loose.clone().repair(false)),
        (loose.clone().priority(1).max_age(age), loose.priority(9)),
        (reliable.clone().queue_bytes(1 << 20), reliable.clone()),
        (reliable.clone().early(true), reliable),
    ];
    thread::scope(|s| {
        for (ours, theirs) in cases {
            s.spawn(move || {
                let ((_, client), (mut got, server)) = play(ours, theirs, &[40, 9000, 41]);
                got.sort_unstable();
                assert_eq!((got, client, server), (vec![40, 41, 9000], None, None));
            });
        }
    });
}
