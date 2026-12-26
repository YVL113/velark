use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};
use velark_native::*;

use super::client::{Client, Dial, PRIVATE};

/// The address the client dials from.
pub(super) const HOME: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 7000);

pub(super) struct Server {
    pub now: Instant,
    /// Where the client's datagrams come from.
    pub from: SocketAddr,
    pub end: Endpoint,
    pub conn: Option<ConnId>,
    pub messages: Vec<(u8, Vec<u8>)>,
    pub closed: Option<CloseReason>,
}

impl Server {
    pub fn connect(cookie: bool) -> (Self, Client) {
        let channels = vec![
            ChannelConfig::unordered(1).repair(false),
            ChannelConfig::latest(2).repair(false),
            ChannelConfig::reliable(3).window(64).repair(false),
            ChannelConfig::reliable(4)
                .ordered(false)
                .window(64)
                .repair(false),
        ];
        Self::with(channels, cookie)
    }

    /// The server's public key.
    pub fn key() -> [u8; 32] {
        Identity::from_private([33; 32]).public()
    }

    /// A server that nobody has dialed yet.
    pub fn listen(channels: Vec<ChannelConfig>, cookie: bool) -> Self {
        let now = Instant::now();
        let identity = Identity::from_private([33; 32]);
        let mut config =
            Config::new(identity, channels).allow(Identity::from_private(PRIVATE).public());
        if cookie {
            config.quick_handshakes_per_second = 0;
        }
        Self {
            now,
            from: HOME,
            end: Endpoint::new(now, config).unwrap(),
            conn: None,
            messages: vec![],
            closed: None,
        }
    }

    pub fn with(channels: Vec<ChannelConfig>, cookie: bool) -> (Self, Client) {
        let mut server = Self::listen(channels, cookie);
        let mut dial = Dial::new(Self::key());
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

    pub fn feed(&mut self, packet: &[u8]) -> Option<Vec<u8>> {
        let mut out = [0; MAX_DATAGRAM];
        let n = self.end.receive(
            self.now,
            self.from,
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

    pub fn send(&mut self, channel: u8, data: &[u8]) -> Vec<u8> {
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

    /// Everything the server wants to put on the wire now.
    pub fn drain(&mut self) -> Vec<Vec<u8>> {
        std::iter::from_fn(|| self.poll()).collect()
    }

    /// Send a message of any size and return its first flight.
    pub fn push(&mut self, channel: u8, data: &[u8]) -> Vec<Vec<u8>> {
        let mut out = [0; MAX_DATAGRAM];
        let id = self.conn.unwrap();
        let (sent, _) = self
            .end
            .send(self.now, id, channel, data, &mut out)
            .unwrap();
        let mut packets = match sent {
            Sent::Datagram(n) => vec![out[..n].to_vec()],
            Sent::Queued => vec![],
        };
        packets.extend(self.drain());
        packets
    }

    /// Let time pass and return what the server sends meanwhile.
    pub fn wait(&mut self, time: Duration) -> Vec<Vec<u8>> {
        let end = self.now + time;
        let mut packets = self.drain();
        while self.now < end {
            self.now += Duration::from_millis(1);
            self.end
                .on_timeout(self.now, |event| panic!("unexpected {event:?}"));
            packets.extend(self.drain());
        }
        packets
    }

    /// Deliver packets and acknowledge them for `time`. Returns the client's messages.
    pub fn settle(
        &mut self,
        client: &mut Client,
        mut packets: Vec<Vec<u8>>,
        time: Duration,
    ) -> Vec<(u8, Vec<u8>)> {
        let end = self.now + time;
        let mut messages = vec![];
        loop {
            let mut ack = false;
            for packet in packets.drain(..) {
                if let Some(got) = client.receive(Duration::ZERO, &packet) {
                    ack |= got.ack;
                    messages.extend(got.messages);
                }
            }
            if ack {
                self.feed(&client.acknowledge(false));
            }
            if self.now >= end {
                return messages;
            }
            packets = self.wait(Duration::from_millis(5));
        }
    }

    pub fn poll(&mut self) -> Option<Vec<u8>> {
        self.poll_to().map(|(_, packet)| packet)
    }

    /// The next datagram and where it goes.
    pub fn poll_to(&mut self) -> Option<(SocketAddr, Vec<u8>)> {
        let mut out = [0; MAX_DATAGRAM];
        let (n, to) = self.end.poll_transmit(self.now, &mut out)?;
        Some((to, out[..n].to_vec()))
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
