//! Rooms in the local network. A room that chose to be found answers whoever asks by UDP.
//! Nothing is announced unasked.
//!
//! An answer is not signed: anybody in the network can answer under any name. The key in it
//! is only proven when the session starts, so people compare its code, and we remember it.
//!
//! A question is `VLKF`, the version, `q`, 8 random bytes and zeros up to 128 bytes. An
//! answer is `VLKF`, the version, `a`, the 8 bytes of the question, the port of the room, its
//! key, and the length of its name and the name. So an answer is never longer than what
//! asked for it.
use crate::{chat::good_name, invite::Broken};
use std::{
    collections::BTreeMap,
    hash::{BuildHasher, RandomState},
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::Path,
    time::Duration,
};
use tokio::{
    net::UdpSocket,
    time::{Instant, sleep, timeout_at},
};
use velark_kit::{PublicKey, key_from_text, key_to_text};

/// Where rooms listen for questions.
pub const PORT: u16 = 47_777;
const HEAD: &[u8] = b"VLKF\x01";
const QUESTION: usize = 128;
/// Without the name.
const ANSWER: usize = HEAD.len() + 1 + 8 + 2 + 32 + 1;
/// Answers a second that a room gives at most, and as many at once.
const PER_SECOND: f64 = 20.0;
/// The most rooms taken from one search, and addresses for each.
const MOST_ROOMS: usize = 64;
const MOST_ADDRESSES: usize = 4;
/// The most rooms remembered, and the longest file read.
const MOST_KNOWN: usize = 100;
const LONGEST_FILE: u64 = 64 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct Room {
    pub name: String,
    pub key: PublicKey,
    /// Where answers with this name and key came from. Never empty.
    pub addrs: Vec<SocketAddr>,
}

/// The start of the key, to read out and compare. 64 bits, so that nobody can make a key
/// that has the same.
pub fn code(key: &PublicKey) -> String {
    let text = key_to_text(key);
    let parts = [&text[..4], &text[4..8], &text[8..12], &text[12..16]];
    parts.join("-")
}

/// Whether an address belongs to a local network. Questions from elsewhere get no answer.
fn is_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_private() || ip.is_link_local() || ip.is_loopback(),
        IpAddr::V6(_) => false,
    }
}

fn question(nonce: [u8; 8]) -> [u8; QUESTION] {
    let mut packet = [0; QUESTION];
    let head = [HEAD, b"q", &nonce].concat();
    packet[..head.len()].copy_from_slice(&head);
    packet
}

/// The nonce of a whole question.
fn asked(packet: &[u8]) -> Option<[u8; 8]> {
    let rest = packet.strip_prefix(HEAD)?.strip_prefix(b"q")?;
    let nonce = rest.first_chunk()?;
    (packet.len() == QUESTION).then_some(*nonce)
}

fn reply(nonce: [u8; 8], port: u16, key: &PublicKey, name: &str) -> Vec<u8> {
    let length = [name.len() as u8];
    let port = port.to_be_bytes();
    [HEAD, b"a", &nonce, &port, key, &length, name.as_bytes()].concat()
}

/// The room in an answer to our question.
fn read_reply(packet: &[u8], nonce: [u8; 8], from: IpAddr) -> Option<Room> {
    let rest = packet.strip_prefix(HEAD)?.strip_prefix(b"a")?;
    let rest = rest.strip_prefix(&nonce)?;
    let (port, rest) = rest.split_first_chunk()?;
    let (key, rest) = rest.split_first_chunk()?;
    let (&length, name) = rest.split_first()?;
    let port = u16::from_be_bytes(*port);
    let name = std::str::from_utf8(name).ok()?;
    let whole = name.len() == usize::from(length);
    (whole && port != 0 && good_name(name)).then(|| Room {
        name: name.into(),
        key: *key,
        addrs: vec![SocketAddr::new(from, port)],
    })
}

/// How many answers may go out now.
struct Budget {
    left: f64,
    since: Instant,
}
impl Budget {
    fn spend(&mut self, now: Instant) -> bool {
        let gained = now.duration_since(self.since).as_secs_f64() * PER_SECOND;
        self.left = (self.left + gained).min(PER_SECOND);
        self.since = now;
        let may = self.left >= 1.0;
        if may {
            self.left -= 1.0;
        }
        may
    }
}

/// Answer the questions that arrive on `socket`, for ever. `port` is that of the room.
pub async fn answer(socket: UdpSocket, port: u16, key: PublicKey, name: String) {
    let mut budget = Budget {
        left: PER_SECOND,
        since: Instant::now(),
    };
    // One more than a question, to tell a longer packet from one.
    let mut packet = [0; QUESTION + 1];
    loop {
        let Ok((length, from)) = socket.recv_from(&mut packet).await else {
            // Windows reports here that an earlier answer met a closed port, or that a
            // packet was too long. Wait, in case the socket is broken for good.
            sleep(Duration::from_millis(10)).await;
            continue;
        };
        let Some(nonce) = asked(&packet[..length]) else {
            continue;
        };
        if is_local(from.ip()) && budget.spend(Instant::now()) {
            // Whoever asked may be gone.
            let _ = socket.send_to(&reply(nonce, port, &key, &name), from).await;
        }
    }
}

/// Where to ask for real: everybody in the network of each of our own addresses.
pub fn broadcast_targets(own: &[IpAddr]) -> Vec<SocketAddr> {
    let mut all = vec![Ipv4Addr::BROADCAST];
    for ip in own {
        if let IpAddr::V4(ip) = ip {
            // The system sends the above on one network only. We do not know the size of
            // the others, and take the usual one.
            let [a, b, c, _] = ip.octets();
            let last = Ipv4Addr::new(a, b, c, 255);
            if ip.is_private() && !all.contains(&last) {
                all.push(last);
            }
        }
    }
    all.into_iter().map(|ip| (ip, PORT).into()).collect()
}

/// Ask at `targets` and collect the rooms that answer within `wait`. `socket` must be
/// allowed to broadcast if a target needs that.
pub async fn find(
    socket: &UdpSocket,
    targets: &[SocketAddr],
    wait: Duration,
) -> io::Result<Vec<Room>> {
    let nonce = RandomState::new()
        .hash_one(std::process::id())
        .to_be_bytes();
    let question = question(nonce);
    let end = Instant::now() + wait;
    let mut rooms: Vec<Room> = Vec::new();
    let mut packet = [0; ANSWER + 33];
    // Twice, since a packet may get lost.
    for until in [end - wait / 2, end] {
        let mut sent = Err(io::Error::from(io::ErrorKind::AddrNotAvailable));
        for target in targets {
            sent = socket.send_to(&question, target).await.map(drop).or(sent);
        }
        sent?;
        // Asks for the time itself: `timeout_at` never ends while packets keep pouring in.
        while Instant::now() < until {
            let Ok(received) = timeout_at(until, socket.recv_from(&mut packet)).await else {
                break;
            };
            let Ok((length, from)) = received else {
                sleep(Duration::from_millis(10)).await;
                continue;
            };
            if !is_local(from.ip()) {
                continue;
            }
            if let Some(room) = read_reply(&packet[..length], nonce, from.ip()) {
                add(&mut rooms, room);
            }
        }
    }
    Ok(rooms)
}

/// Answers with the same name and key are one room, however many ways lead there.
fn add(rooms: &mut Vec<Room>, new: Room) {
    let full = rooms.len() >= MOST_ROOMS;
    let same = rooms
        .iter_mut()
        .find(|r| r.name == new.name && r.key == new.key);
    match same {
        Some(room) => {
            if room.addrs.len() < MOST_ADDRESSES && !room.addrs.contains(&new.addrs[0]) {
                room.addrs.extend(new.addrs);
            }
        }
        None if !full => rooms.push(new),
        None => {}
    }
}

/// The keys of rooms entered before, by name in small letters.
pub type Known = BTreeMap<String, PublicKey>;

/// An absent or unreadable file knows nothing. Lines are a key and a name.
pub fn recall(path: &Path) -> io::Result<Known> {
    let mut text = String::new();
    match std::fs::File::open(path) {
        Ok(file) => file.take(LONGEST_FILE).read_to_string(&mut text)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e),
    };
    let entry = |line: &str| {
        let (key, name) = line.split_once(' ')?;
        Some((name.to_lowercase(), key_from_text(key)?))
    };
    Ok(text.lines().filter_map(entry).take(MOST_KNOWN).collect())
}

/// Add a room, unless its name has a key already or there are too many.
pub fn remember(path: &Path, name: &str, key: &PublicKey) -> io::Result<()> {
    let known = recall(path)?;
    let name = name.to_lowercase();
    if known.contains_key(&name) || known.len() >= MOST_KNOWN || !good_name(&name) {
        return Ok(());
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    // The last line may lack its end, if somebody edited the file or it was cut off.
    writeln!(file, "\n{} {name}", key_to_text(key))
}

/// Whether this can only be meant as a code. A room may call itself anything, also this.
fn is_code(text: &str) -> bool {
    let digits = text.replace('-', "");
    digits.len() == 16 && digits.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether the user has reason to trust the key of this room: they gave its code, or were
/// there before. Otherwise anybody in the network may have answered.
pub fn vouched(room: &Room, wanted: &str, known: &Known) -> bool {
    is_code(wanted) || known.get(&room.name.to_lowercase()) == Some(&room.key)
}

/// The room meant by `wanted`, which is its name or its code. Never guesses between two
/// keys, and never takes another key for a name than the one remembered.
pub fn choose<'a>(rooms: &'a [Room], wanted: &str, known: &Known) -> Result<&'a Room, String> {
    let lower = wanted.to_lowercase();
    // Whoever gives the code has compared it.
    let bare = |text: &str| text.replace('-', "");
    if let Some(room) = rooms.iter().find(|r| bare(&code(&r.key)) == bare(&lower)) {
        return Ok(room);
    }
    if is_code(wanted) {
        return Err(format!(
            "no room with the code {wanted} answered. `velark-voice find` lists those that do"
        ));
    }
    let named: Vec<_> = rooms
        .iter()
        .filter(|r| r.name.to_lowercase() == lower)
        .collect();
    let Some(&first) = named.first() else {
        // Too short to be taken for an invite, so most likely the start of one.
        if lower.starts_with("vlk") {
            return Err(Broken::Damaged.to_string());
        }
        return Err(format!(
            "no room called {wanted} answered. `velark-voice find` lists those that do. The \
             host has to start with --nearby, and some networks, as in hotels, keep \
             computers apart: then paste an invite instead"
        ));
    };
    let codes: Vec<_> = named.iter().map(|r| code(&r.key)).collect();
    let codes = codes.join(", ");
    if let Some(key) = known.get(&lower) {
        return named.into_iter().find(|r| r.key == *key).ok_or_else(|| {
            format!(
                "STOP: the room called {wanted} has another key than last time ({codes}, \
                 it was {}). Somebody may be posing as it. Ask the host for the code, then \
                 join with `velark-voice join <code> <name>`. To trust the new key for \
                 good, delete the line of {wanted} in velark-voice.known",
                code(key)
            )
        });
    }
    if named.iter().any(|r| r.key != first.key) {
        return Err(format!(
            "several rooms call themselves {wanted}: {codes}. Ask your host which code is \
             theirs, then join with `velark-voice join <code> <name>`"
        ));
    }
    Ok(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u8) -> PublicKey {
        [n; 32]
    }
    fn room(name: &str, n: u8) -> Room {
        Room {
            name: name.into(),
            key: key(n),
            addrs: vec!["127.0.0.1:7000".parse().unwrap()],
        }
    }
    /// Never anything but loopback: no test asks the real network.
    async fn socket() -> (UdpSocket, SocketAddr) {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        (socket, addr)
    }
    async fn host(name: &str, port: u16, n: u8) -> SocketAddr {
        let (socket, addr) = socket().await;
        tokio::spawn(answer(socket, port, key(n), name.into()));
        addr
    }

    #[test]
    fn a_name_that_looks_like_a_code_is_not_one() {
        let posing = Room {
            name: code(&[1; 32]),
            key: [2; 32],
            addrs: vec![([127, 0, 0, 1], 7000).into()],
        };
        let known = Known::new();
        for wanted in [code(&[1; 32]), code(&[1; 32]).replace('-', "")] {
            assert!(choose(std::slice::from_ref(&posing), &wanted, &known).is_err());
        }
    }

    #[test]
    fn a_room_is_vouched_for_by_its_code_or_an_earlier_visit() {
        let room = Room {
            name: "Ann".into(),
            key: [1; 32],
            addrs: vec![([127, 0, 0, 1], 7000).into()],
        };
        let (nobody, ann) = (Known::new(), Known::from([("ann".to_owned(), [1; 32])]));
        let other = Known::from([("ann".to_owned(), [2; 32])]);
        assert!(!vouched(&room, "ann", &nobody));
        assert!(!vouched(&room, "ann", &other));
        assert!(vouched(&room, "ANN", &ann));
        assert!(vouched(&room, &code(&room.key), &nobody));
    }

    #[tokio::test]
    async fn rooms_that_answer_are_found() {
        let targets = [host("ann", 7000, 1).await, host("ben", 7005, 2).await];
        let (asker, _) = socket().await;
        let wait = Duration::from_millis(400);
        let mut rooms = find(&asker, &targets, wait).await.unwrap();
        rooms.sort_by(|a, b| a.name.cmp(&b.name));
        // Asked twice, listed once.
        assert_eq!(rooms.len(), 2, "{rooms:?}");
        assert_eq!(rooms[0], room("ann", 1));
        assert_eq!(rooms[1].addrs, ["127.0.0.1:7005".parse().unwrap()]);
    }

    /// What comes back within a moment.
    async fn answers(socket: &UdpSocket) -> Vec<usize> {
        let mut lengths = vec![];
        let mut packet = [0; 512];
        let end = Instant::now() + Duration::from_millis(200);
        while let Ok(Ok((length, _))) = timeout_at(end, socket.recv_from(&mut packet)).await {
            lengths.push(length);
        }
        lengths
    }

    #[tokio::test]
    async fn only_whole_questions_are_answered_and_never_with_more() {
        let target = host(&"n".repeat(32), 7000, 1).await;
        let (asker, _) = socket().await;
        let good = question([7; 8]);
        let mut other_version = good;
        other_version[4] = 2;
        let longer = [&good[..], &[0]].concat();
        for bad in [
            &good[..14],
            &good[..127],
            &longer,
            &[0; 2000],
            &other_version,
            &reply([7; 8], 7000, &key(2), "eve"),
            &[0; QUESTION],
            b"",
        ] {
            asker.send_to(bad, target).await.unwrap();
        }
        assert_eq!(answers(&asker).await, [0; 0]);
        asker.send_to(&good, target).await.unwrap();
        let got = answers(&asker).await;
        assert_eq!(got, [ANSWER + 32]);
        assert!(got[0] <= good.len());
    }

    #[tokio::test]
    async fn a_flood_of_questions_gets_few_answers() {
        let target = host("ann", 7000, 1).await;
        let (asker, _) = socket().await;
        let started = Instant::now();
        for _ in 0..200 {
            asker.send_to(&question([1; 8]), target).await.unwrap();
        }
        let got = answers(&asker).await.len() as f64;
        let most = PER_SECOND * (1.0 + started.elapsed().as_secs_f64());
        assert!(got >= 1.0 && got <= most, "{got} of 200, at most {most}");
    }

    #[test]
    fn the_budget_fills_again_but_not_past_its_size() {
        let start = Instant::now();
        let mut budget = Budget {
            left: PER_SECOND,
            since: start,
        };
        let spent = |budget: &mut Budget, at| (0..1000).filter(|_| budget.spend(at)).count();
        assert_eq!(spent(&mut budget, start), 20);
        assert_eq!(spent(&mut budget, start + Duration::from_millis(500)), 10);
        assert_eq!(spent(&mut budget, start + Duration::from_secs(60)), 20);
    }

    #[test]
    fn only_the_local_network_is_answered() {
        for ip in [
            "192.168.1.2",
            "10.9.9.9",
            "172.31.0.1",
            "169.254.3.4",
            "127.0.0.1",
        ] {
            assert!(is_local(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "8.8.8.8",
            "172.32.0.1",
            "100.64.0.1",
            "203.0.113.1",
            "fe80::1",
        ] {
            assert!(!is_local(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn answers_with_bad_contents_are_dropped() {
        let from: IpAddr = "192.168.1.9".parse().unwrap();
        let read = |packet: &[u8]| read_reply(packet, [3; 8], from);
        let good = reply([3; 8], 7000, &key(1), "ann");
        let found = read(&good).unwrap();
        assert_eq!(found.addrs, ["192.168.1.9:7000".parse().unwrap()]);
        for end in 0..good.len() {
            assert_eq!(read(&good[..end]), None, "{end}");
        }
        assert_eq!(read(&[&good[..], b"x"].concat()), None);
        assert_eq!(read_reply(&good, [4; 8], from), None, "not our question");
        assert_eq!(read(&reply([3; 8], 0, &key(1), "ann")), None);
        let long = "n".repeat(33);
        for name in ["", "a b", "a\x1b[2J", "nna\u{202e}", "a\u{200b}nn", &long] {
            assert_eq!(read(&reply([3; 8], 7000, &key(1), name)), None, "{name:?}");
        }
    }

    #[test]
    fn a_network_full_of_answers_fills_a_short_list() {
        let mut rooms = vec![];
        for n in 0..1000u16 {
            add(&mut rooms, room(&n.to_string(), 1));
            let mut again = room("0", 1);
            again.addrs = vec![SocketAddr::from(([10, 0, 0, 1], n + 1))];
            add(&mut rooms, again);
        }
        assert_eq!(rooms.len(), MOST_ROOMS);
        assert_eq!(rooms[0].addrs.len(), MOST_ADDRESSES);
    }

    #[test]
    fn everybody_in_each_own_network_is_asked() {
        let own = ["192.168.5.7", "192.168.5.8", "100.64.1.1"].map(|ip| ip.parse().unwrap());
        let targets = broadcast_targets(&own)
            .iter()
            .map(SocketAddr::to_string)
            .collect::<Vec<_>>();
        assert_eq!(targets, ["255.255.255.255:47777", "192.168.5.255:47777"]);
    }

    #[test]
    fn a_name_is_not_taken_over_by_another_key() {
        let nobody = Known::new();
        let ann = [room("ann", 1)];
        assert_eq!(choose(&ann, "Ann", &nobody).unwrap().key, key(1));
        assert!(
            choose(&ann, "ben", &nobody)
                .unwrap_err()
                .contains("--nearby")
        );
        let cut = choose(&ann, "vlk04m2g", &nobody).unwrap_err();
        assert!(cut.contains("not complete"), "{cut}");
        let bare = code(&key(1)).replace('-', "");
        assert!(choose(&ann, &bare, &nobody).is_ok());
        // Two claim the name: only a code decides.
        let two = [room("ann", 2), room("ann", 1)];
        let error = choose(&two, "ann", &nobody).unwrap_err();
        assert!(error.contains(&code(&key(1))) && error.contains(&code(&key(2))));
        assert_eq!(choose(&two, &code(&key(1)), &nobody).unwrap().key, key(1));
        let known = Known::from([("ann".to_string(), key(1))]);
        assert_eq!(choose(&two, "ann", &known).unwrap().key, key(1));
        let error = choose(&two[..1], "ann", &known).unwrap_err();
        assert!(error.starts_with("STOP"), "{error}");
        assert_eq!(code(&key(0xab)), "abab-abab-abab-abab");
    }

    #[test]
    fn the_first_key_of_a_name_is_the_one_kept() {
        let path = std::env::temp_dir().join(format!("velark-known-{}", std::process::id()));
        assert_eq!(recall(&path).unwrap(), Known::new());
        std::fs::write(&path, "no end of the line").unwrap();
        remember(&path, "Ann", &key(1)).unwrap();
        remember(&path, "ann", &key(2)).unwrap();
        remember(&path, "ben", &key(3)).unwrap();
        let kept = recall(&path).unwrap();
        for n in 0..200 {
            remember(&path, &format!("r{n}"), &key(4)).unwrap();
        }
        let full = recall(&path).unwrap().len();
        std::fs::write(&path, b"not a key\n\nxx yy\n").unwrap();
        let junk = recall(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(kept.get("ann"), Some(&key(1)));
        assert_eq!(kept.get("ben"), Some(&key(3)));
        assert_eq!(full, MOST_KNOWN);
        assert_eq!(junk, Known::new());
    }
}
