use std::time::{Duration, Instant};
use velark_native::*;

use super::client::{Client, Dial, PRIVATE};

struct Server {
    now: Instant,
    end: Endpoint,
    conn: Option<ConnId>,
    messages: Vec<(u8, Vec<u8>)>,
    closed: Option<CloseReason>,
}

impl Server {
    fn connect(cookie: bool) -> (Self, Client) {
        let now = Instant::now();
        let identity = Identity::from_private([33; 32]);
        let mut dial = Dial::new(identity.public());
        let mut lines = include_str!("../vectors/init.txt")
            .lines()
            .map(crate::vectors::hex);
        assert_eq!(lines.next().unwrap(), PRIVATE);
        assert_eq!(lines.next().unwrap(), super::client::EPHEMERAL);
        assert_eq!(lines.next().unwrap(), [33; 32]);
        let mut init = lines.next().unwrap();
        assert_eq!(init.len(), 148);
        init.resize(1200, 0);
        assert_eq!(dial.init.as_slice(), init);

        let channels = vec![
            ChannelConfig::unordered(1).repair(false),
            ChannelConfig::latest(2).repair(false),
            ChannelConfig::reliable(3).window(64).repair(false),
        ];
        let mut config =
            Config::new(identity, channels).allow(Identity::from_private(PRIVATE).public());
        if cookie {
            config.quick_handshakes_per_second = 0;
        }
        let mut server = Self {
            now,
            end: Endpoint::new(now, config).unwrap(),
            conn: None,
            messages: vec![],
            closed: None,
        };
        if cookie {
            let answer = server.feed(&dial.init).expect("cookie");
            dial.cookie(&answer).unwrap();
        }
        let response = server.feed(&dial.init).expect("response");
        if cookie {
            // Lose RESPONSE. Retry the same INIT.
            server.now += Duration::from_millis(250);
            assert_eq!(server.feed(&dial.init).unwrap(), response);
        }
        let mut client = dial.finish(&response).expect("Noise message 2");
        assert!(server.conn.is_none());
        server.feed(&client.seal(&[1]));
        assert!(server.conn.is_some());
        (server, client)
    }

    fn feed(&mut self, packet: &[u8]) -> Option<Vec<u8>> {
        let mut out = [0; MAX_DATAGRAM];
        let from = ([192, 0, 2, 1], 7000).into();
        let n =
            self.end.receive(
                self.now,
                from,
                &mut packet.to_vec(),
                &mut out,
                |event| match event {
                    Event::Connected { conn, .. } => assert!(self.conn.replace(conn).is_none()),
                    Event::Message {
                        channel, payload, ..
                    } => self.messages.push((channel, payload.to_vec())),
                    Event::Closed { reason, .. } => self.closed = Some(reason),
                },
            )?;
        Some(out[..n].to_vec())
    }

    fn send(&mut self, channel: u8, data: &[u8]) -> Vec<u8> {
        let mut out = [0; MAX_DATAGRAM];
        let id = self.conn.unwrap();
        let (Sent::Datagram(n), _) = self
            .end
            .send(self.now, id, channel, data, &mut out)
            .unwrap()
        else {
            panic!("queued")
        };
        out[..n].to_vec()
    }

    fn poll(&mut self) -> Option<Vec<u8>> {
        let mut out = [0; MAX_DATAGRAM];
        let (n, _) = self.end.poll_transmit(self.now, &mut out)?;
        Some(out[..n].to_vec())
    }
}

#[test]
fn cookie_loss_and_retry() {
    let (mut server, mut client) = Server::connect(true);
    let now = Duration::ZERO;
    let _lost = client.send(3, b"request");
    server.feed(&client.retry().unwrap());
    server.feed(&client.retry().unwrap());
    assert_eq!(server.messages, [(3, b"request".to_vec())]);

    let lost = server.send(3, b"one");
    let second = server.send(3, b"two");
    assert!(client.receive(now, &second).unwrap().messages.is_empty());
    server.feed(&client.acknowledge(true));
    let lost_at = server.now;
    // Before it repeats the message, it may only ask whether we are still there.
    let got = loop {
        server.now = server.end.next_timeout().unwrap();
        assert!(server.now < lost_at + Duration::from_secs(1), "no repeat");
        server
            .end
            .on_timeout(server.now, |_| panic!("unexpected timeout event"));
        let mut packets = std::iter::from_fn(|| server.poll());
        let got = packets.find_map(|p| {
            let got = client.receive(now, &p).unwrap();
            (!got.messages.is_empty()).then_some(got)
        });
        if let Some(got) = got {
            break got;
        }
    };
    assert_eq!(got.messages, [(3, b"one".to_vec()), (3, b"two".to_vec())]);
    assert!(
        client
            .receive(Duration::from_secs(1), &lost)
            .unwrap()
            .messages
            .is_empty()
    );
    server.feed(&client.acknowledge(false));
    assert!(client.retry().is_none());
    server.feed(&client.close(0x1234));
    assert_eq!(server.closed, Some(CloseReason::Peer(0x1234)));
}

#[test]
fn direct_and_key_change() {
    let (mut server, mut client) = Server::connect(false);
    let now = Duration::ZERO;
    let before = client.send(1, b"old");
    assert_eq!(before[0], 0x41);
    server.feed(&before);
    client.rotate();
    let after = client.send(2, b"new");
    assert_eq!(after[0], 0x40);
    server.feed(&after);
    server.feed(&before);
    assert_eq!(
        server.messages,
        [(1, b"old".to_vec()), (2, b"new".to_vec())]
    );
    for channel in [1, 2, 3] {
        let packet = server.send(channel, &[channel; 180]);
        let mut bad = packet.clone();
        bad[10] ^= 1;
        assert!(client.receive(now, &bad).is_none());
        let got = client.receive(now, &packet).unwrap();
        assert_eq!(got.messages, [(channel, vec![channel; 180])]);
        assert!(got.ack);
        assert!(client.receive(now, &packet).is_none());
        server.feed(&client.acknowledge(false));
    }
    server.end.close(server.conn.unwrap(), 456);
    assert_eq!(
        client.receive(now, &server.poll().unwrap()).unwrap().close,
        Some(456)
    );
}

#[test]
fn server_key_change() {
    let (mut server, mut client) = Server::connect(false);
    for i in 1..=12 {
        server.now += Duration::from_secs(10);
        server.feed(&client.seal(&[1]));
        let packet = server.send(1, &[i]);
        if i == 12 {
            assert_eq!(packet[0], 0x40);
            assert_eq!(packet[5..9], (1u32 << 20).to_be_bytes());
        }
        let got = client
            .receive(Duration::from_secs(10 * u64::from(i)), &packet)
            .unwrap();
        assert_eq!(got.messages, [(1, vec![i])]);
        server.feed(&client.acknowledge(false));
    }
    assert!(server.closed.is_none());
}
