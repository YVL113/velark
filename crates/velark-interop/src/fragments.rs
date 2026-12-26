//! Messages that need several packets, in both directions.
use std::time::Duration;

use super::client::Client;
use super::endpoint::Server;
use super::message::{Channels, halves};

const WHILE: Duration = Duration::from_millis(100);

/// Bytes that show a piece in the wrong place.
fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| seed.wrapping_add((i / 7) as u8)).collect()
}

/// Seal reliable frames, deliver them in `order` and let the server acknowledge.
fn send_reliable(server: &mut Server, client: &mut Client, frames: &[Vec<u8>], order: &[usize]) {
    let packets: Vec<_> = frames.iter().map(|f| client.reliable(f)).collect();
    for &i in order {
        server.feed(&packets[i]);
    }
    let answer = server.wait(WHILE);
    server.settle(client, answer, Duration::ZERO);
}

#[test]
fn client_fragments() {
    let (mut server, mut client) = Server::connect(false);
    for channel in [1, 2] {
        let old = body(channel, 2 * 1120 + 1);
        let new = body(channel + 100, 4000);
        let first: Vec<_> = client.fragments(channel, &old);
        let second = client.fragments(channel, &new);
        assert_eq!((first.len(), second.len()), (3, 4));
        let mut packets: Vec<_> = first.iter().map(|f| client.seal(f)).collect();
        // The last fragment of the old message arrives after the new one.
        let late = packets.pop().unwrap();
        packets.extend(second.iter().rev().map(|f| client.seal(f)));
        packets.push(late);
        // A second copy of a fragment in a new packet changes nothing.
        packets.push(client.seal(&second[0]));
        for p in &packets {
            server.feed(p);
        }
        let got = std::mem::take(&mut server.messages);
        if channel == 1 {
            assert_eq!(got, [(1, new), (1, old)]);
        } else {
            assert_eq!(got, [(2, new)]);
        }
    }
    assert!(server.closed.is_none());
}

#[test]
fn client_segments_and_halves() {
    let (mut server, mut client) = Server::connect(false);
    for channel in [3, 4] {
        let first = body(channel, 2500);
        // 1400 byte segments only fit a datagram as halves. One odd length.
        let second = body(channel + 100, 1400 + 1121);
        let a = client.segments(channel, &first, 1000);
        let b: Vec<_> = client
            .segments(channel, &second, 1400)
            .iter()
            .flat_map(|s| halves(s))
            .collect();
        assert_eq!((a.len(), b.len()), (3, 4));
        let frames = [a, b].concat();
        // The first segment of all comes last.
        send_reliable(&mut server, &mut client, &frames, &[6, 4, 5, 3, 1, 2]);
        let got = std::mem::take(&mut server.messages);
        if channel == 3 {
            assert_eq!(got, []);
        } else {
            assert_eq!(got, [(4, second.clone())]);
        }
        // Its retransmission completes the rest.
        let again = client.retry().unwrap();
        server.feed(&again);
        let answer = server.wait(WHILE);
        server.settle(&mut client, answer, Duration::ZERO);
        assert!(client.retry().is_none(), "all acknowledged");
        let got = std::mem::take(&mut server.messages);
        if channel == 3 {
            assert_eq!(got, [(3, first), (3, second)]);
        } else {
            assert_eq!(got, [(4, first)]);
        }
    }
    assert!(server.closed.is_none());
}

#[test]
fn server_fragments_and_segments() {
    let (mut server, mut client) = Server::connect(false);
    for channel in [1, 2, 3, 4] {
        let message = body(channel, 3 * 1400 + 5);
        let mut packets = server.push(channel, &message);
        assert!(packets.len() >= 4);
        packets.reverse();
        let got = server.settle(&mut client, packets, WHILE);
        assert_eq!(got, [(channel, message)]);
    }
    assert!(server.closed.is_none());
}

#[test]
fn server_repeats_a_lost_segment() {
    let (mut server, mut client) = Server::connect(false);
    for channel in [3, 4] {
        let first = body(channel, 3000);
        let mut packets = server.push(channel, &first);
        packets.remove(0);
        // Without order, a later message does not wait for the gap.
        packets.extend(server.push(channel, b"next"));
        let now: Vec<_> = packets
            .drain(..)
            .flat_map(|p| client.receive(Duration::ZERO, &p).unwrap().messages)
            .collect();
        if channel == 3 {
            assert_eq!(now, []);
        } else {
            assert_eq!(now, [(4, b"next".to_vec())]);
        }
        server.feed(&client.acknowledge(false));
        let got = server.settle(&mut client, vec![], Duration::from_secs(1));
        if channel == 3 {
            assert_eq!(got, [(3, first), (3, b"next".to_vec())]);
        } else {
            assert_eq!(got, [(4, first)]);
        }
    }
}

/// The server only cuts halves after a path shrank, which `Endpoint` does not do here.
#[test]
fn client_reads_halves() {
    let mut sender = Channels::default();
    let mut receiver = Channels::default();
    let message = body(9, 1400 + 1121);
    let mut frames: Vec<_> = sender
        .segments(3, &message, 1400)
        .iter()
        .flat_map(|s| halves(s))
        .collect();
    frames.reverse();
    let mut got = vec![];
    for frame in &frames {
        let mut input = &frame[1..];
        receiver.receive(frame[0], &mut input, &mut got).unwrap();
        assert!(input.is_empty());
    }
    assert_eq!(got, [(3, message)]);
}
