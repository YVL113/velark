//! Lost packets made good by parity and sums, in both directions.
use std::collections::VecDeque;
use std::time::Duration;

use velark_native::ChannelConfig;

use super::client::{Client, Delivery};
use super::endpoint::Server;
use super::message::Channels;
use super::repair;

const NOW: Duration = Duration::ZERO;
/// Half of the simulated round trip.
const HALF: Duration = Duration::from_millis(20);

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| seed.wrapping_add((i / 7) as u8)).collect()
}

/// Deadlines shorter than a round trip, so that only redundancy helps.
fn connect() -> (Server, Client) {
    let age = Duration::from_millis(30);
    let channels = vec![
        ChannelConfig::unordered(1).max_age(age),
        ChannelConfig::latest(2).max_age(age),
        ChannelConfig::reliable(3).window(64),
        ChannelConfig::reliable(4).ordered(false).window(64),
    ];
    Server::with(channels, false)
}

/// Client packets repaired at the server.
#[test]
fn client_parity() {
    let (mut server, mut client) = connect();
    for (channel, lost) in [(1, [0, 2]), (2, [1, 3])] {
        // Four fragments, the last one short.
        let message = body(channel, 3 * 1120 + 77);
        let frames = client.fragments(channel, &message);
        for (i, frame) in frames.iter().enumerate() {
            let packet = client.seal(frame);
            if !lost.contains(&i) {
                server.feed(&packet);
            }
        }
        assert!(server.messages.is_empty());
        for row in [5, 0] {
            let parity = Channels::parity(&frames[0], &message, row);
            server.feed(&client.seal(&parity));
        }
        assert_eq!(std::mem::take(&mut server.messages), [(channel, message)]);
    }
    assert!(server.closed.is_none());
}

/// The server answers a sum with REBUILT, so nothing is sent again.
#[test]
fn client_sums() {
    let (mut server, mut client) = connect();
    // The first sum makes the server keep small frames. It covers the PING before it,
    // which has none.
    let ping = client.next_pn();
    server.feed(&client.seal(&[1]));
    let first = client.packet_with_sum(0, &[(ping, &[])], &[1]);
    server.feed(&first);

    let mut sent = vec![];
    let messages: [(u8, &[u8]); 3] = [(1, b"one"), (3, &[2; 300]), (4, b"three")];
    for (channel, message) in messages {
        let frame = if channel < 3 {
            client.fragments(channel, message).remove(0)
        } else {
            client.segments(channel, message, 300).remove(0)
        };
        let pn = client.next_pn();
        let packet = if channel < 3 {
            client.seal(&frame)
        } else {
            client.reliable(&frame)
        };
        sent.push((pn, frame, packet));
    }
    // Two of the three are lost. Two rows rebuild them, the second with a long mask.
    server.feed(&sent[1].2);
    let covered: Vec<_> = sent.iter().map(|(pn, f, _)| (*pn, &f[..])).collect();
    for row in [3, 130] {
        let packet = client.packet_with_sum(row, &covered, &[]);
        server.feed(&packet);
    }
    server.messages.sort();
    let mut want = messages.map(|(channel, body)| (channel, body.to_vec()));
    want.sort();
    assert_eq!(server.messages, want);
    // REBUILT alone must clear the lost frame: no ACK covers it.
    let answer = server.wait(Duration::from_millis(50));
    for packet in answer {
        client.receive(NOW, &packet).unwrap();
    }
    assert!(client.retry().is_none());
    assert!(server.closed.is_none());
}

#[test]
fn parity_vectors() {
    let (mut server, mut client) = connect();
    let (message, rows) = crate::vectors::parity();
    let frames = client.fragments(1, &message);
    for (row, parity) in &rows {
        assert_eq!(&Channels::parity(&frames[0], &message, *row), parity);
    }
    // All four fragments are lost. The four rows alone rebuild them.
    for (_, parity) in &rows {
        server.feed(&client.seal(parity));
    }
    assert_eq!(server.messages, [(1, message)]);
}

#[test]
fn sum_vectors() {
    let (mut server, mut client) = connect();
    let ping = client.next_pn();
    server.feed(&client.seal(&[1]));
    server.feed(&client.packet_with_sum(0, &[(ping, &[])], &[1]));
    let (packets, sums) = crate::vectors::sums();
    for (i, (pn, frame)) in packets.iter().enumerate() {
        assert_eq!(client.next_pn(), *pn);
        let packet = client.seal(frame);
        if i == 1 {
            server.feed(&packet);
        }
    }
    let covered = [&packets[0], &packets[2]].map(|(pn, f)| (*pn, &f[..]));
    for (pn, frame) in &sums {
        assert_eq!(client.next_pn(), *pn);
        let row = frame[1];
        assert_eq!(&repair::sum(row, *pn, &covered), frame);
        server.feed(&client.seal(frame));
    }
    server.messages.sort();
    let want = [
        (1, b"one".to_vec()),
        (2, vec![7; 9]),
        (3, b"three!!".to_vec()),
    ];
    assert_eq!(server.messages, want);
}

/// Exchange packets over a path with a 40 ms round trip that loses every `drop`th
/// server packet, until the server has nothing left to say.
struct Path {
    server: Server,
    client: Client,
    count: usize,
    drop: usize,
}

impl Path {
    fn new(drop: usize) -> Self {
        let (server, client) = connect();
        Self {
            server,
            client,
            count: 0,
            drop,
        }
    }

    fn deliver(&mut self, packets: Vec<Vec<u8>>, lose: impl Fn(usize) -> bool) -> Vec<Delivery> {
        let mut got = vec![];
        for (i, packet) in packets.into_iter().enumerate() {
            self.count += 1;
            if !lose(i) && !self.count.is_multiple_of(self.drop) {
                got.extend(self.client.receive(NOW, &packet));
            }
        }
        got
    }

    /// One round trip: deliver, then return the acknowledgement. Gives what comes next.
    fn round(&mut self, packets: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
        let mut next = self.server.wait(HALF);
        self.deliver(packets, |_| false);
        let ack = self.client.acknowledge(false);
        next.extend(self.server.wait(HALF));
        self.server.feed(&ack);
        next.extend(self.server.drain());
        next
    }

    /// Lossy traffic until the server has measured the path.
    fn learn(&mut self, channel: u8, len: usize) {
        for i in 0..150 {
            let packets = self.server.push(channel, &body(i, len));
            let next = self.round(packets);
            self.round(next);
        }
        // Quiet, so that nothing is outstanding.
        self.drop = usize::MAX;
        let mut next = vec![];
        for _ in 0..50 {
            next = self.round(next);
        }
    }
}

#[test]
fn server_parity() {
    let mut path = Path::new(9);
    path.learn(1, 6000);
    let before = path.client.channels.rebuilt;
    let message = body(200, 6000);
    let mut packets = path.server.push(1, &message);
    packets.extend(path.server.wait(HALF));
    assert!(packets.len() > 6, "no parity in {} packets", packets.len());
    // Lose the second fragment. Nothing is acknowledged, so nothing is sent again.
    let got = path.deliver(packets, |i| i == 1);
    let messages: Vec<_> = got.into_iter().flat_map(|d| d.messages).collect();
    assert_eq!(messages, [(1, message)]);
    assert_eq!(path.client.channels.rebuilt, before + 1);
}

#[test]
fn server_sums() {
    let mut path = Path::new(9);
    path.learn(3, 200);
    // One message on its way primes the client, the next one is lost.
    for (i, lose) in [(0, false), (1, true)] {
        let message = body(i, 200);
        let mut packets = path.server.push(3, &message);
        packets.extend(path.server.wait(HALF));
        assert!(packets.len() > 1, "no sum follows");
        let got = path.deliver(packets, |i| lose && i == 0);
        let rebuilt: usize = got.iter().map(|d| d.rebuilt.len()).sum();
        let messages: Vec<_> = got.into_iter().flat_map(|d| d.messages).collect();
        assert_eq!(messages, [(3, message)]);
        assert_eq!(rebuilt, usize::from(lose));
        path.server.feed(&path.client.acknowledge(false));
    }
    // Told by REBUILT, the server does not send the message again.
    for packet in path.server.wait(Duration::from_secs(1)) {
        assert_eq!(path.client.receive(NOW, &packet).unwrap().data, 0);
    }
}

/// A steady stream, where one sum covers several packets.
#[test]
fn server_sums_over_a_stream() {
    let (mut server, mut client) = connect();
    let mut down = VecDeque::new();
    let mut up = VecDeque::new();
    let (mut count, mut rebuilt) = (0, 0);
    for step in 0..600u32 {
        let mut message = step.to_be_bytes().to_vec();
        message.resize(100, step as u8);
        let mut packets = server.push(1, &message);
        packets.extend(server.wait(Duration::from_millis(2)));
        down.push_back(packets);
        // Ten steps, 20 ms, in each direction.
        if down.len() > 10 {
            let mut ack = false;
            for packet in down.pop_front().unwrap() {
                count += 1;
                if count % 30 == 0 {
                    continue;
                }
                let Some(got) = client.receive(NOW, &packet) else {
                    continue;
                };
                ack |= got.ack;
                rebuilt += got.rebuilt.len();
                for (channel, message) in got.messages {
                    let step = u32::from_be_bytes(message[..4].try_into().unwrap());
                    assert_eq!((channel, message.len()), (1, 100));
                    assert!(message[4..].iter().all(|&b| b == step as u8));
                }
            }
            up.push_back(ack.then(|| client.acknowledge(false)));
        }
        if up.len() > 10
            && let Some(ack) = up.pop_front().unwrap()
        {
            server.feed(&ack);
        }
    }
    assert!(rebuilt > 10, "only {rebuilt} rebuilt");
    assert!(server.closed.is_none());
}
