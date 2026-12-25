use super::*;
use std::collections::VecDeque;

const ROOM: PublicKey = [7; 32];
const SECRET: Secret = Secret([9; 16]);

fn person(me: u32, name: &str) -> Private {
    Private::new(SECRET, ROOM, name, me).unwrap()
}

/// A room that passes everything on and keeps a copy.
#[derive(Default)]
struct Room {
    here: BTreeMap<u32, Private>,
    seen: Vec<(u32, Vec<u8>)>,
    said: Vec<(u32, String, String)>,
}
impl Room {
    fn enter(&mut self, new: Private) {
        let me = new.me;
        self.here.insert(me, new);
        let all: Vec<u32> = self.here.keys().copied().collect();
        let mut out = VecDeque::new();
        for &other in all.iter().filter(|m| **m != me) {
            for (at, who) in [(other, me), (me, other)] {
                let hello = self.here.get_mut(&at).unwrap().joined(who);
                out.extend(hello.map(|body| (at, body)));
            }
        }
        self.pass_on(out);
    }
    fn leave(&mut self, gone: u32) -> Private {
        let gone_one = self.here.remove(&gone).unwrap();
        let mut out = VecDeque::new();
        for (&me, person) in &mut self.here {
            out.extend(person.left(gone).map(|body| (me, body)));
        }
        self.pass_on(out);
        gone_one
    }
    fn pass_on(&mut self, mut out: VecDeque<(u32, Vec<u8>)>) {
        while let Some((from, body)) = out.pop_front() {
            for (&me, person) in self.here.iter_mut().filter(|(m, _)| **m != from) {
                match person.receive(from, &body) {
                    Got::Handshake(reply) => out.extend(reply.map(|r| (me, r))),
                    Got::Said { name, body, missed } => {
                        assert_eq!(missed, 0);
                        self.said.push((me, name, String::from_utf8(body).unwrap()));
                    }
                    Got::File(_) | Got::Hears { .. } | Got::Refused => {}
                }
            }
            self.seen.push((from, body));
        }
    }
    fn say(&mut self, from: u32, text: &str) -> Vec<(u32, String, String)> {
        let body = self.here.get_mut(&from).unwrap().say(text.as_bytes());
        self.pass_on([(from, body.unwrap())].into());
        std::mem::take(&mut self.said)
    }
}
fn pair() -> Room {
    let mut room = Room::default();
    room.enter(person(1, "ann"));
    room.enter(person(2, "ben"));
    room
}

#[test]
fn everybody_understands_everybody_whoever_came_first() {
    let mut room = Room::default();
    // A number can be given again, so the newcomer is not always the highest.
    let people = [(5, "ann"), (2, "ben"), (9, "mia"), (1, "leo"), (7, "kim")];
    for (n, (id, name)) in people.into_iter().enumerate() {
        room.enter(person(id, name));
        assert!(room.here.values().all(|p| p.strangers().next().is_none()));
        for (from, name) in &people[..=n] {
            let heard = room.say(*from, "hello");
            assert_eq!(heard.len(), n);
            assert!(heard.iter().all(|h| h.1 == *name && h.2 == "hello"));
            let frame = room.here.get_mut(from).unwrap().talk(&[3; 483]).unwrap();
            assert_eq!(frame.len(), 483 + EXTRA);
            for (_, other) in room.here.iter_mut().filter(|(m, _)| *m != from) {
                assert_eq!(other.hear(*from, &frame).unwrap(), [3; 483]);
                assert_eq!(other.hear(*from, &frame), None, "again");
            }
        }
    }
}

#[test]
fn the_room_finds_nothing_readable() {
    let mut room = pair();
    room.say(1, "the treasure is under the oak");
    let all: Vec<u8> = room.seen.iter().flat_map(|(_, b)| b.clone()).collect();
    let has = |what: &[u8]| all.windows(what.len()).any(|w| w == what);
    assert!(!has(b"treasure") && !has(b"ann") && !has(b"ben"));
    assert!(!has(&SECRET.0));
    let ann = &room.here[&1].ours;
    assert!(!has(&*ann.chat.root) && !has(&*ann.voice.root));
}

#[test]
fn without_the_secret_nobody_takes_part() {
    for (secret, room_key) in [(Secret([8; 16]), ROOM), (SECRET, [6; 32])] {
        for id in [1, 3] {
            let mut room = Room::default();
            room.enter(person(2, "ann"));
            room.enter(Private::new(secret, room_key, "eve", id).unwrap());
            assert_eq!(room.here[&2].strangers().collect::<Vec<_>>(), [id]);
            assert_eq!(room.here[&id].name(2), None);
            assert_eq!(room.say(2, "secret"), []);
            assert_eq!(room.say(id, "it is me, ann"), []);
        }
    }
    // Nor who just writes, or speaks, as in a room that is not private.
    let mut room = pair();
    let ann = room.here.get_mut(&1).unwrap();
    for body in [
        &b"hello"[..],
        b"",
        &[MARK],
        &[MARK, SAID],
        &[MARK, 99, 0, 0, 0, 1],
    ] {
        assert_eq!(ann.receive(2, body), Got::Refused);
        assert_eq!(ann.receive(3, body), Got::Refused);
    }
    assert_eq!(ann.hear(2, &[0; 483]), None);
}

#[test]
fn who_comes_later_cannot_read_what_was_said_before() {
    let mut room = pair();
    room.say(1, "before mia");
    let voice = room.here.get_mut(&1).unwrap().talk(b"voice").unwrap();
    let before = room.seen.clone();
    room.enter(person(3, "mia"));
    let mia = room.here.get_mut(&3).unwrap();
    // Even if she had not looked at the counts.
    let Some(Peer::Met(ann)) = mia.peers.get_mut(&1) else {
        panic!()
    };
    let chat = std::mem::take(&mut ann.chains.chat.count);
    let voices = std::mem::take(&mut ann.chains.voice.count);
    for (from, body) in before {
        assert!(!matches!(mia.receive(from, &body), Got::Said { .. }));
    }
    assert_eq!(mia.hear(1, &voice), None);
    let Some(Peer::Met(ann)) = mia.peers.get_mut(&1) else {
        panic!()
    };
    (ann.chains.chat.count, ann.chains.voice.count) = (chat, voices);
    assert_eq!(room.say(1, "after").len(), 2);
}

#[test]
fn who_left_cannot_read_on_not_even_with_the_room() {
    let mut room = pair();
    room.enter(person(3, "mia"));
    let start = room.seen.len();
    let mut mia = room.leave(3);
    assert!(room.seen.len() > start, "nobody gave out new keys");
    for round in ["after", "and later"] {
        assert_eq!(room.say(1, round), [(2, "ann".into(), round.into())]);
        assert_eq!(room.say(2, round), [(1, "ben".into(), round.into())]);
    }
    let voice = room.here.get_mut(&1).unwrap().talk(b"voice").unwrap();
    for (from, body) in room.seen[start..].iter().cloned() {
        assert!(!matches!(mia.receive(from, &body), Got::Said { .. }));
    }
    assert_eq!(mia.hear(1, &voice), None);
    assert_eq!(
        room.here.get_mut(&2).unwrap().hear(1, &voice).unwrap(),
        b"voice"
    );
    // Nor speak for those whose keys they had.
    let Some(Peer::Met(ann)) = mia.peers.get_mut(&1) else {
        panic!()
    };
    let mut forged = vec![MARK, SAID];
    ann.chains.chat.count += 9;
    ann.chains
        .chat
        .seal(&mut forged, b"send money", &[])
        .unwrap();
    let ben = room.here.get_mut(&2).unwrap();
    assert_eq!(ben.receive(1, &forged), Got::Refused);
    // Whoever comes then understands all.
    room.enter(person(4, "leo"));
    for from in [1, 2, 4] {
        assert_eq!(room.say(from, "hello").len(), 2);
    }
}

#[test]
fn many_coming_and_going_still_understand_each_other() {
    let mut room = Room::default();
    for id in 1..=12 {
        room.enter(person(id, &format!("p{id}")));
        if id % 3 == 0 {
            room.leave(id - 1);
        }
    }
    let here: Vec<u32> = room.here.keys().copied().collect();
    assert_eq!(here.len(), 8);
    for from in here {
        assert_eq!(room.say(from, "hello").len(), 7);
    }
}

#[test]
fn new_keys_cost_no_word_that_was_on_its_way() {
    let mut room = pair();
    room.enter(person(3, "mia"));
    let talk = |room: &mut Room, what: &[u8]| {
        let ann = room.here.get_mut(&1).unwrap();
        ann.talk(what).unwrap()
    };
    let (first, second) = (talk(&mut room, b"1"), talk(&mut room, b"2"));
    let held_back = room.here.get_mut(&1).unwrap().say(b"lost");
    assert!(held_back.is_some());
    room.leave(3);
    let third = talk(&mut room, b"3");
    let next = room.here.get_mut(&1).unwrap().say(b"next").unwrap();
    let ben = room.here.get_mut(&2).unwrap();
    assert_eq!(ben.hear(1, &first).unwrap(), b"1");
    assert_eq!(ben.hear(1, &first), None, "again");
    assert_eq!(ben.hear(1, &third).unwrap(), b"3");
    assert_eq!(ben.hear(1, &second), None, "the old key is gone by now");
    // And it still shows that the room kept something.
    let Got::Said { missed, .. } = ben.receive(1, &next) else {
        panic!()
    };
    assert_eq!(missed, 1);
}

#[test]
fn forged_new_keys_change_nothing() {
    let mut room = pair();
    room.enter(person(3, "mia"));
    let start = room.seen.len();
    let ann = room.here.get_mut(&1).unwrap();
    let genuine = ann.left(3).unwrap();
    let ben = room.here.get_mut(&2).unwrap();
    for at in [6, 40, genuine.len() - 1] {
        let mut bad = genuine.clone();
        bad[at] ^= 1;
        assert_eq!(ben.receive(1, &bad), Got::Refused);
    }
    for length in 0..genuine.len() {
        assert_eq!(ben.receive(1, &genuine[..length]), Got::Refused);
    }
    assert_eq!(ben.receive(3, &genuine), Got::Refused, "of another");
    assert_eq!(ben.receive(1, &genuine), Got::Handshake(None));
    assert_eq!(ben.receive(1, &genuine), Got::Refused, "again");
    assert_eq!(room.seen.len(), start);
}

#[test]
fn a_stranger_who_leaves_changes_no_keys() {
    let mut room = pair();
    let ann = room.here.get_mut(&1).unwrap();
    ann.joined(9);
    assert_eq!(ann.left(9), None);
    assert_eq!(ann.left(8), None);
}

#[test]
fn the_room_cannot_repeat_change_or_swap_anything() {
    let mut room = pair();
    room.say(1, "yes");
    let (_, yes) = room.seen.pop().unwrap();
    let ben = room.here.get_mut(&2).unwrap();
    assert_eq!(ben.receive(1, &yes), Got::Refused, "said once only");
    let ann = room.here.get_mut(&1).unwrap();
    let no = ann.say(b"no").unwrap();
    let frame = ann.talk(b"frame").unwrap();
    assert_eq!(
        ann.receive(2, &no),
        Got::Refused,
        "not as if ben had said it"
    );
    let ben = room.here.get_mut(&2).unwrap();
    for at in 0..no.len() {
        let mut wrong = no.clone();
        wrong[at] ^= 1;
        assert!(!matches!(ben.receive(1, &wrong), Got::Said { .. }), "{at}");
    }
    for end in 0..no.len() {
        assert_eq!(ben.receive(1, &no[..end]), Got::Refused);
    }
    // Voice is no text and text is no voice.
    let as_text = [&[MARK, SAID][..], &frame].concat();
    assert_eq!(ben.receive(1, &as_text), Got::Refused);
    assert_eq!(ben.hear(1, &no[2..]), None);
    // None of that has harmed the genuine ones.
    assert!(matches!(ben.receive(1, &no), Got::Said { missed: 0, .. }));
    assert_eq!(ben.hear(1, &frame).unwrap(), b"frame");
}

#[test]
fn a_message_held_back_is_noticed() {
    let mut room = pair();
    let ann = room.here.get_mut(&1).unwrap();
    let all = ["do", "not", "go"].map(|text| ann.say(text.as_bytes()).unwrap());
    let ben = room.here.get_mut(&2).unwrap();
    assert!(matches!(
        ben.receive(1, &all[0]),
        Got::Said { missed: 0, .. }
    ));
    assert!(matches!(
        ben.receive(1, &all[2]),
        Got::Said { missed: 1, .. }
    ));
    assert_eq!(ben.receive(1, &all[1]), Got::Refused, "too late");
}

#[test]
fn an_old_visit_cannot_be_played_again() {
    let mut old = pair();
    old.say(1, "come at once");
    let seen = old.seen;
    // Ben is new, under the same number, and the room plays ann from its recording.
    let mut ben = person(2, "ben");
    assert_eq!(ben.joined(1), None);
    for (from, body) in &seen {
        if *from == 1 {
            assert!(!matches!(ben.receive(1, body), Got::Said { .. }));
        }
    }
    assert_eq!(ben.name(1), None);
    // Nor ben to a new ann.
    let mut ann = person(1, "ann");
    ann.joined(2).unwrap();
    for (from, body) in &seen {
        if *from == 2 {
            assert_eq!(ann.receive(2, body), Got::Refused);
        }
    }
    // The genuine answer still works after all that.
    let hello = {
        let mut fresh = person(1, "ann");
        fresh.joined(2).unwrap()
    };
    let mut ben = person(2, "ben");
    ben.joined(1);
    assert!(matches!(ben.receive(1, &hello), Got::Handshake(Some(_))));
    assert_eq!(ben.receive(1, &hello), Got::Refused, "once for each member");
}

#[test]
fn a_forged_step_does_not_spoil_the_genuine_one() {
    let (mut ann, mut ben) = (person(1, "ann"), person(2, "ben"));
    let spoil = |who: &mut Private, from: u32, good: &[u8]| {
        for at in [6, 40, good.len() - 1] {
            let mut bad = good.to_vec();
            bad[at] ^= 1;
            assert_eq!(who.receive(from, &bad), Got::Refused);
        }
        assert_eq!(who.receive(from, &good[..20]), Got::Refused);
        match who.receive(from, good) {
            Got::Handshake(next) => next,
            _ => panic!("the genuine one is refused"),
        }
    };
    let hello = ann.joined(2).unwrap();
    ben.joined(1);
    let answer = spoil(&mut ben, 1, &hello).unwrap();
    let keys = spoil(&mut ann, 2, &answer).unwrap();
    assert_eq!(spoil(&mut ben, 1, &keys), None);
    assert_eq!((ann.name(2), ben.name(1)), (Some("ben"), Some("ann")));
}

#[test]
fn a_mirror_is_no_friend() {
    let mut ann = person(1, "ann");
    let hello = ann.joined(2).unwrap();
    let mut to_ann = hello.clone();
    to_ann[2..6].copy_from_slice(&1u32.to_be_bytes());
    for from in [0, 1, 2, 3] {
        assert!(!matches!(
            ann.receive(from, &hello),
            Got::Handshake(Some(_))
        ));
        assert_eq!(ann.receive(from, &to_ann), Got::Refused);
    }
    assert_eq!(ann.name(2), None);
}

#[test]
fn the_keys_say_who_it_is_and_not_the_room() {
    let mut room = pair();
    assert_eq!(room.here[&2].name(1), Some("ann"));
    assert_eq!(room.here[&1].name(2), Some("ben"));
    // Somebody who comes back is another member.
    room.here.remove(&2);
    room.here.get_mut(&1).unwrap().left(2);
    assert_eq!(room.here[&1].name(2), None);
    room.enter(person(3, "ben"));
    assert_eq!(room.here[&1].name(3), Some("ben"));
    // A name that could deceive is none.
    room.enter(person(4, "a\u{202e}b"));
    assert_eq!(room.here[&1].name(4), None);
}

#[test]
fn someone_silent_is_still_understood_after_many_came() {
    let mut room = pair();
    let ann = room.here.get_mut(&1).unwrap();
    for _ in 0..MOST_STEPS {
        ann.ours.next();
    }
    assert_eq!(room.say(1, "still here").len(), 1);
    // A number that the room made up costs little and changes nothing.
    let mut wrong = room.here.get_mut(&1).unwrap().say(b"x").unwrap();
    wrong[2..6].copy_from_slice(&u32::MAX.to_be_bytes());
    assert_eq!(
        room.here.get_mut(&2).unwrap().receive(1, &wrong),
        Got::Refused
    );
    let next = room.here.get_mut(&1).unwrap().say(b"y").unwrap();
    let got = room.here.get_mut(&2).unwrap().receive(1, &next);
    assert!(matches!(got, Got::Said { missed: 1, .. }));
}

#[test]
fn a_count_is_never_used_twice() {
    let mut chain = Chain::new(Key::default(), 0, u32::MAX - 1);
    let mut out = vec![];
    assert!(chain.seal(&mut out, b"last", &[]).is_some());
    let length = out.len();
    assert!(chain.seal(&mut out, b"one too many", &[]).is_none());
    assert_eq!(out.len(), length);
}

#[test]
fn a_number_made_up_far_ahead_is_cheap_the_second_time() {
    let mut room = pair();
    let good = room.here.get_mut(&1).unwrap().say(b"x").unwrap();
    let ben = room.here.get_mut(&2).unwrap();
    let mut bad = good.clone();
    bad[2..6].copy_from_slice(&MOST_STEPS.to_be_bytes());
    let start = std::time::Instant::now();
    for _ in 0..1000 {
        assert_eq!(ben.receive(1, &bad), Got::Refused);
    }
    // Hashed anew each time, this takes many seconds in a test build.
    assert!(start.elapsed().as_secs() < 3, "{:?}", start.elapsed());
    assert!(matches!(ben.receive(1, &good), Got::Said { missed: 0, .. }));
}

/// What waits for somebody to take it.
enum News {
    Joined(u32),
    Left(u32),
    Message(u32, Vec<u8>),
}

/// A server that keeps to the rules, with a queue to and from everybody. What somebody said
/// can be passed on after it was told that they left, as the server of the kit does it.
struct Server {
    dice: u64,
    here: BTreeMap<u32, Private>,
    down: BTreeMap<u32, VecDeque<News>>,
    up: BTreeMap<u32, VecDeque<Vec<u8>>>,
    gone: Vec<Private>,
    next: u32,
    counts: std::collections::BTreeSet<(u32, u32)>,
}
impl Server {
    fn roll(&mut self, below: usize) -> usize {
        self.dice ^= self.dice << 13;
        self.dice ^= self.dice >> 7;
        self.dice ^= self.dice << 17;
        (self.dice >> 8) as usize % below.max(1)
    }
    fn send(&mut self, from: u32, body: Option<Vec<u8>>) {
        if let Some(body) = body {
            self.up.entry(from).or_default().push_back(body);
        }
    }
    fn join(&mut self) {
        let me = self.next;
        self.next += 1;
        let mut new = person(me, "p");
        let others: Vec<u32> = self.here.keys().copied().collect();
        for &other in &others {
            self.down
                .get_mut(&other)
                .unwrap()
                .push_back(News::Joined(me));
            // As `meet_all` does it, before any event.
            let hello = new.joined(other);
            self.send(me, hello);
        }
        self.down
            .insert(me, others.into_iter().map(News::Joined).collect());
        self.here.insert(me, new);
    }
    fn leave(&mut self) {
        let at = self.roll(self.here.len());
        let Some(&who) = self.here.keys().nth(at) else {
            return;
        };
        self.gone.extend(self.here.remove(&who));
        self.down.remove(&who);
        for queue in self.down.values_mut() {
            queue.push_back(News::Left(who));
        }
    }
    fn pass_on(&mut self) -> bool {
        let waiting: Vec<u32> = (self.up.iter())
            .filter(|(_, q)| !q.is_empty())
            .map(|(m, _)| *m)
            .collect();
        let Some(&from) = waiting.get(self.roll(waiting.len())) else {
            return false;
        };
        let body = self.up.get_mut(&from).unwrap().pop_front().unwrap();
        for (_, queue) in self.down.iter_mut().filter(|(m, _)| **m != from) {
            queue.push_back(News::Message(from, body.clone()));
        }
        true
    }
    fn take(&mut self) -> bool {
        let waiting: Vec<u32> = (self.down.iter())
            .filter(|(_, q)| !q.is_empty())
            .map(|(m, _)| *m)
            .collect();
        let Some(&me) = waiting.get(self.roll(waiting.len())) else {
            return false;
        };
        let news = self.down.get_mut(&me).unwrap().pop_front().unwrap();
        let person = self.here.get_mut(&me).unwrap();
        let out = match news {
            News::Joined(who) => person.joined(who),
            News::Left(who) => person.left(who),
            News::Message(from, body) => {
                let met = person.name(from).is_some();
                match person.receive(from, &body) {
                    Got::Handshake(reply) => reply,
                    Got::Said { missed, .. } => {
                        assert_eq!(missed, 0);
                        None
                    }
                    // Keys and words of a friend are never to be refused.
                    Got::File(_) | Got::Hears { .. } | Got::Refused => {
                        assert!(!met || body[1] == HELLO, "refused kind {}", body[1]);
                        None
                    }
                }
            }
        };
        self.send(me, out);
        true
    }
    fn say(&mut self) {
        let at = self.roll(self.here.len());
        let Some((&me, person)) = self.here.iter_mut().nth(at) else {
            return;
        };
        let said = person.say(b"words").unwrap();
        let count = u32::from_be_bytes(said[6..10].try_into().unwrap());
        assert!(self.counts.insert((me, count)), "a count used twice");
        self.send(me, Some(said));
    }
    fn calm_down(&mut self) {
        loop {
            let passed = self.pass_on();
            let taken = self.take();
            if !passed && !taken {
                break;
            }
        }
    }
}

/// Whether `from` could still be read by who has this old key of theirs.
fn follows(old: &Chain, now: &Chain) -> bool {
    let mut root = old.root.clone();
    (0..40).any(|_| {
        let same = *root == *now.root;
        root = derive(&root, b"next");
        same
    })
}

#[test]
fn in_any_order_those_here_understand_each_other_and_nobody_else_does() {
    for seed in 1..=150u64 {
        let mut server = Server {
            dice: seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1,
            here: BTreeMap::new(),
            down: BTreeMap::new(),
            up: BTreeMap::new(),
            gone: vec![],
            next: 1,
            counts: Default::default(),
        };
        let mut joins = 0;
        for _ in 0..300 {
            match server.roll(40) {
                0 | 1 if joins < 12 => {
                    server.join();
                    joins += 1;
                }
                2 => server.leave(),
                3..=6 => server.say(),
                7..=20 => {
                    server.pass_on();
                }
                _ => {
                    server.take();
                }
            }
        }
        server.calm_down();
        let present: Vec<u32> = server.here.keys().copied().collect();
        for (&me, person) in &server.here {
            let holders: Vec<u32> = person.holders().collect();
            let others: Vec<u32> = present.iter().copied().filter(|m| *m != me).collect();
            assert_eq!(holders, others, "seed {seed}: who has the keys of {me}");
            assert!(person.strangers().next().is_none(), "seed {seed}");
        }
        for &from in &present {
            let person = server.here.get_mut(&from).unwrap();
            let said = person.say(b"at last").unwrap();
            let frame = person.talk(b"frame").unwrap();
            for (_, other) in server.here.iter_mut().filter(|(m, _)| **m != from) {
                let got = other.receive(from, &said);
                assert!(matches!(got, Got::Said { .. }), "seed {seed}");
                assert!(other.hear(from, &frame).is_some(), "seed {seed}");
            }
            for old in &mut server.gone {
                assert!(!matches!(old.receive(from, &said), Got::Said { .. }));
                assert!(old.hear(from, &frame).is_none(), "seed {seed}");
                if let Some(Peer::Met(friend)) = old.peers.get(&from) {
                    let now = &server.here[&from].ours;
                    assert!(!follows(&friend.chains.chat, &now.chat), "seed {seed}");
                    assert!(!follows(&friend.chains.voice, &now.voice), "seed {seed}");
                }
            }
        }
    }
}

#[test]
fn a_hello_passed_on_after_its_sender_left_gets_no_keys() {
    let (mut ann, mut ben) = (person(1, "ann"), person(2, "ben"));
    let hello = ann.joined(2).unwrap();
    ben.joined(1);
    ben.left(1);
    assert_eq!(ben.receive(1, &hello), Got::Refused);
    assert_eq!(ben.holders().count(), 0);
}

#[test]
fn what_is_about_files_is_only_for_whom_it_is_for() {
    let mut room = pair();
    room.enter(person(3, "eve"));
    let ann = room.here.get_mut(&1).unwrap();
    let (one, all) = (ann.tell(2, b"for ben"), ann.tell(ALL, b"for all"));
    let (one, all) = (one.unwrap(), all.unwrap());
    assert_eq!((route(&one), route(&all)), (Route::One(2), Route::Others));
    let mut hears = |who: u32, body: &[u8]| room.here.get_mut(&who).unwrap().receive(1, body);
    assert_eq!(hears(3, &one), Got::Handshake(None));
    // The room cannot send it to somebody else instead, change it, or repeat it.
    let mut other = one.clone();
    other[5] = 3;
    assert_eq!(hears(3, &other), Got::Refused);
    let mut changed = one.clone();
    *changed.last_mut().unwrap() ^= 1;
    assert_eq!(hears(2, &changed), Got::Refused);
    assert_eq!(hears(2, &one), Got::File(b"for ben".into()));
    assert_eq!(hears(2, &one), Got::Refused);
    for who in [2, 3] {
        assert_eq!(hears(who, &all), Got::File(b"for all".into()));
    }
    // Chat goes on, and nothing of it seems held back.
    assert_eq!(room.say(1, "hello").len(), 2);
}

#[test]
fn who_left_or_comes_later_gets_nothing_of_a_file() {
    let mut room = pair();
    room.enter(person(3, "eve"));
    let send = |room: &mut Room| room.here.get_mut(&1).unwrap().tell(ALL, b"part").unwrap();
    let early = send(&mut room);
    // Nothing is said in between, so these keys follow from the chat alone.
    room.enter(person(4, "kim"));
    let kim = room.here.get_mut(&4).unwrap();
    assert_eq!(kim.receive(1, &early), Got::Refused);
    let before = send(&mut room);
    let mut eve = room.leave(3);
    let after = send(&mut room);
    assert_eq!(eve.receive(1, &before), Got::File(b"part".into()));
    assert_eq!(eve.receive(1, &after), Got::Refused);
    for who in [2, 4] {
        let person = room.here.get_mut(&who).unwrap();
        assert_eq!(person.receive(1, &after), Got::File(b"part".into()));
        assert_eq!(person.receive(1, &before), Got::Refused, "of before");
    }
}

#[test]
fn a_key_for_files_is_never_used_twice_for_the_same_count() {
    let mut room = pair();
    let ann = room.here.get_mut(&1).unwrap();
    let mut heads = std::collections::BTreeSet::new();
    for step in 0..30 {
        assert!(heads.insert(ann.tell(2, b"x").unwrap()[6..6 + HEAD].to_vec()));
        match step % 3 {
            0 => ann.ours.next(),
            1 => ann.ours.renew(),
            _ => {}
        }
    }
    // Without new keys after somebody left, nothing goes out any more.
    ann.ours.chat.count = u32::MAX;
    assert_eq!(ann.tell(2, b"x"), None);
}

#[test]
fn who_understands_the_codec_says_so_and_is_answered() {
    let mut ann = person(7, "ann");
    let asks = |got| match got {
        Got::Hears { asks } => Some(asks),
        _ => None,
    };
    assert_eq!(asks(ann.receive(8, &hears(ALL))), Some(true));
    assert_eq!(asks(ann.receive(8, &hears(7))), Some(false));
    assert_eq!(asks(ann.receive(8, &hears(9))), None, "it is for another");
    assert_eq!(route(&hears(ALL)), Route::Others);
    assert_eq!(route(&hears(7)), Route::One(7));
}
