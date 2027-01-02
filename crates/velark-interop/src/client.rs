use std::collections::BTreeSet;
use std::time::Duration;

use ring::{aead, hmac};

use super::message::{Channels, FRAGMENT};
use super::repair::{self, SYMBOL, Sums};

pub(super) type Bytes = Vec<u8>;
type Key = [u8; 32];
const MTU: usize = 1200;
const EPOCH: u64 = 1 << 20;

// Fixed dial and ephemeral key for reproducible test transcripts only.
const PREFIX: &[u8; 16] = b"\x01VN\x05test01234567";
pub(super) const PRIVATE: Key = [11; 32];
pub(super) const EPHEMERAL: Key = [22; 32];

/// What an extended RESPONSE adds.
pub(super) struct Resume {
    pub taken: bool,
    pub token: [u8; 36],
}

/// An extended INIT, whose payload repeats the cookie or token in front of it. Another
/// cookie therefore needs another Noise message, and so another ephemeral key.
pub(super) struct Early {
    pub init: [u8; MTU],
    dial: Dial,
}

impl Early {
    /// `proof` is a cookie, a token or zeros, `token` the token the dial started with.
    pub fn new(
        server: Key,
        nonce: u8,
        ephemeral: u8,
        proof: &[u8; 36],
        token: Option<&[u8; 36]>,
        message: Option<(u8, &[u8])>,
    ) -> Self {
        let mut prefix = *PREFIX;
        prefix[3] = 6;
        prefix[15] = nonce;
        let (channel, body) = message.unwrap_or((0, &[]));
        assert!(body.len() <= 1000);
        let mut payload = proof.to_vec();
        payload.extend([u8::from(message.is_some()), channel]);
        payload.extend((body.len() as u16).to_be_bytes());
        // A token starts with its nonce.
        payload.extend(token.map_or(&[0; 12][..], |t| &t[..12]));
        payload.extend(body);
        payload.resize(1052, 0);
        let mut noise = initiator(server, &[ephemeral; 32], &prefix);
        let mut init = [0; MTU];
        init[..16].copy_from_slice(&prefix);
        init[16..52].copy_from_slice(proof);
        let n = noise.write_message(&payload, &mut init[52..]).unwrap();
        assert_eq!(n, MTU - 52);
        let dial = Dial { init, noise };
        Self { init, dial }
    }

    /// The 36 bytes of a COOKIE that answers this INIT.
    pub fn cookie(&self, packet: &[u8]) -> Option<[u8; 36]> {
        if packet.len() != 49 || packet[0] != 2 || packet[1..13] != self.init[4..16] {
            return None;
        }
        packet[13..].try_into().ok()
    }

    pub fn finish(self, packet: &[u8]) -> Option<(Client, Resume)> {
        let mut payload = [0; 41];
        let client = self.dial.respond(packet, &mut payload)?;
        let resume = Resume {
            taken: match payload[4] {
                0 => false,
                1 => true,
                _ => return None,
            },
            token: payload[5..].try_into().unwrap(),
        };
        Some((client, resume))
    }
}

fn initiator(server: Key, ephemeral: &Key, prefix: &[u8; 16]) -> snow::HandshakeState {
    let prologue = [b"velark-native/3".as_slice(), prefix].concat();
    snow::Builder::new("Noise_IK_25519_ChaChaPoly_BLAKE2s".parse().unwrap())
        .local_private_key(&PRIVATE)
        .unwrap()
        .remote_public_key(&server)
        .unwrap()
        .fixed_ephemeral_key_for_testing_only(ephemeral)
        .prologue(&prologue)
        .unwrap()
        .build_initiator()
        .unwrap()
}

/// One ordinary client handshake with a reusable INIT datagram.
pub(super) struct Dial {
    pub init: [u8; MTU],
    noise: snow::HandshakeState,
}

impl Dial {
    pub fn new(server: Key) -> Self {
        let mut noise = initiator(server, &EPHEMERAL, PREFIX);
        let mut init = [0; MTU];
        init[..16].copy_from_slice(PREFIX);
        assert_eq!(noise.write_message(&[], &mut init[52..]).unwrap(), 96);
        Self { init, noise }
    }

    /// Install a matching challenge without changing the Noise transcript.
    pub fn cookie(&mut self, packet: &[u8]) -> Option<()> {
        if packet.len() != 49 || packet[0] != 2 || packet[1..13] != PREFIX[4..] {
            return None;
        }
        self.init[16..52].copy_from_slice(&packet[13..]);
        Some(())
    }

    /// Authenticate RESPONSE and switch to the two directional secrets.
    pub fn finish(self, packet: &[u8]) -> Option<Client> {
        self.respond(packet, &mut [0; 4])
    }

    /// The payload starts with the server's session id and fills `payload`.
    fn respond(mut self, packet: &[u8], payload: &mut [u8]) -> Option<Client> {
        // Type, client id, ephemeral key, payload and tag.
        if packet.len() != 53 + payload.len() || packet[0] != 3 || packet[1..5] != PREFIX[4..8] {
            return None;
        }
        if self.noise.read_message(&packet[5..], payload).ok()? != payload.len() {
            return None;
        }
        let (tx, rx) = self.noise.dangerously_get_raw_split();
        let hash = self.noise.get_handshake_hash();
        Some(Client {
            server: payload[..4].try_into().unwrap(),
            tx: Traffic::new(&tx, hash),
            rx: Traffic::new(&rx, hash),
            ..Client::default()
        })
    }
}

// All HKDF outputs fit in the first SHA-256 block.
fn expand(key: &Key, label: &[u8], context: &[u8]) -> Key {
    let key = hmac::Key::new(hmac::HMAC_SHA256, key);
    let input = [b"velark-native/1 ", label, context, &[1]].concat();
    hmac::sign(&key, &input).as_ref().try_into().unwrap()
}

#[derive(Default)]
struct Traffic {
    secret: Key,
    epoch: u64,
}

impl Traffic {
    fn new(split: &Key, hash: &[u8]) -> Self {
        Self {
            secret: expand(split, b"traffic", hash),
            epoch: 0,
        }
    }

    fn next(&self) -> Self {
        Self {
            secret: expand(&self.secret, b"update", &[]),
            epoch: self.epoch + 1,
        }
    }

    fn cipher(&self, pn: u64) -> (aead::LessSafeKey, aead::Nonce) {
        let key = expand(&self.secret, b"key", &[]);
        let key = aead::UnboundKey::new(&aead::AES_256_GCM, &key).unwrap();
        let mut iv = [0; 12];
        iv.copy_from_slice(&expand(&self.secret, b"iv", &[])[..12]);
        for (byte, mask) in iv[4..].iter_mut().zip(pn.to_be_bytes()) {
            *byte ^= mask;
        }
        (
            aead::LessSafeKey::new(key),
            aead::Nonce::assume_unique_for_key(iv),
        )
    }
}

pub(super) fn take<const N: usize>(input: &mut &[u8]) -> Option<[u8; N]> {
    let (head, tail) = input.split_first_chunk()?;
    *input = tail;
    Some(*head)
}

pub(super) fn number(input: &mut &[u8], short: bool, expected: u64) -> Option<u64> {
    let delta = if short {
        u16::from_be_bytes(take(input)?).wrapping_sub(expected as u16) as i16 as i64
    } else {
        u32::from_be_bytes(take(input)?).wrapping_sub(expected as u32) as i32 as i64
    };
    expected.checked_add_signed(delta)
}

#[derive(Default)]
struct Window(BTreeSet<u64>);

impl Window {
    fn expected(&self) -> u64 {
        self.0.last().map_or(0, |n| n + 1)
    }

    fn fresh(&self, n: u64) -> bool {
        n >= self.expected().saturating_sub(960) && !self.0.contains(&n)
    }

    fn insert(&mut self, n: u64) {
        self.0.insert(n);
        let floor = self.expected().saturating_sub(960);
        while self.0.first().is_some_and(|&x| x < floor) {
            self.0.pop_first();
        }
    }

    fn ack(&self, long: bool) -> Option<Bytes> {
        let &high = self.0.last()?;
        let mut words = [0u64; 4];
        for &n in self.0.range(high.saturating_sub(255)..) {
            let i = (high - n) as usize;
            words[i / 64] |= 1 << (i % 64);
        }
        // The harness acknowledges immediately, so delay is zero.
        if long || words[1..] != [0; 3] {
            let mut frame = vec![0x47];
            frame.extend((high as u32).to_be_bytes());
            // Nor does it send much, so the arrival time does not matter either.
            frame.extend([0; 5]);
            frame.extend(words.into_iter().flat_map(u64::to_be_bytes));
            Some(frame)
        } else {
            let mut frame = vec![0x43];
            frame.extend((high as u16).to_be_bytes());
            frame.extend([0, 0]);
            frame.extend(words[0].to_le_bytes());
            Some(frame)
        }
    }
}

/// One test session. The caller drives time, retransmission and key changes.
#[derive(Default)]
pub(super) struct Client {
    server: [u8; 4],
    tx: Traffic,
    rx: Traffic,
    previous: Option<(Traffic, Duration)>,
    next: u64,
    confirmed: u64,
    gap: std::ops::Range<u64>,
    packets: Window,
    /// Unacknowledged reliable frames and the packets that carried each.
    pending: Vec<(Window, Bytes)>,
    pub channels: Channels,
    sums: Sums,
    /// Rebuilt packets still to be reported.
    rebuilt: Vec<u64>,
    closed: bool,
}

/// Effects of one authenticated datagram, including any released backlog.
#[derive(Default, Debug)]
pub(super) struct Delivery {
    pub messages: Vec<(u8, Bytes)>,
    pub close: Option<u16>,
    pub ack: bool,
    /// Message frames in the datagram itself.
    pub data: usize,
    /// Packets rebuilt from sums.
    pub rebuilt: Vec<u64>,
    /// Token of a PATH_CHALLENGE, to be returned.
    pub challenge: Option<[u8; 8]>,
}

impl Client {
    /// Simulate the send key timer firing.
    pub fn rotate(&mut self) {
        self.tx = self.tx.next();
        self.gap = self.next..self.tx.epoch * EPOCH;
        self.next = self.gap.end;
    }

    /// The number that the next packet gets.
    pub fn next_pn(&self) -> u64 {
        self.next
    }

    /// Assign the next packet number and authenticate the complete header.
    pub fn seal(&mut self, frames: &[u8]) -> Bytes {
        assert!(!self.closed && frames.len() <= MTU - 25);
        let pn = self.next;
        self.next += 1;
        if pn / EPOCH > self.tx.epoch {
            self.tx = self.tx.next();
        }
        let short = pn - self.confirmed < 1 << 14;
        let mut header = vec![0x40 | u8::from(short)];
        header.extend(self.server);
        if short {
            header.extend((pn as u16).to_be_bytes());
        } else {
            header.extend((pn as u32).to_be_bytes());
        }
        let (key, nonce) = self.tx.cipher(pn);
        let mut body = frames.to_vec();
        key.seal_in_place_append_tag(nonce, aead::Aad::from(&header), &mut body)
            .unwrap();
        header.extend(body);
        header
    }

    /// A packet with `frames` and a sum over earlier packets' small frames.
    pub fn packet_with_sum(&mut self, row: u8, packets: &[(u64, &[u8])], frames: &[u8]) -> Bytes {
        let pn = self.next;
        self.seal(&[frames, &repair::sum(row, pn, packets)].concat())
    }

    /// Answer a PATH_CHALLENGE.
    pub fn path_response(&mut self, token: [u8; 8]) -> Bytes {
        self.seal(&[&[5][..], &token].concat())
    }

    /// Report received packets immediately, optionally forcing a full ACK.
    pub fn acknowledge(&mut self, long: bool) -> Bytes {
        let mut frames = self.packets.ack(long).unwrap();
        if let Some(&newest) = self.rebuilt.iter().max() {
            let bitmap = self
                .rebuilt
                .drain(..)
                .filter(|pn| newest - pn < 16)
                .fold(0u16, |bits, pn| bits | 1 << (newest - pn));
            frames.push(8);
            frames.extend((newest as u16).to_be_bytes());
            frames.extend(bitmap.to_be_bytes());
        }
        self.seal(&frames)
    }

    /// Send a message that fits one packet.
    pub fn send(&mut self, channel: u8, body: &[u8]) -> Bytes {
        if channel < 3 {
            assert!(body.len() <= FRAGMENT);
            let frames = self.channels.fragments(channel, body);
            return self.seal(&frames[0]);
        }
        let frames = self.channels.segments(channel, body, FRAGMENT);
        assert_eq!(frames.len(), 1);
        self.reliable(&frames[0])
    }

    /// Frames of an unreliable message, to be sealed by the caller.
    pub fn fragments(&mut self, channel: u8, body: &[u8]) -> Vec<Bytes> {
        self.channels.fragments(channel, body)
    }

    /// Frames of a reliable message, to be sent with `reliable`.
    pub fn segments(&mut self, channel: u8, body: &[u8], size: usize) -> Vec<Bytes> {
        self.channels.segments(channel, body, size)
    }

    /// Seal a segment or half and keep it until it is acknowledged.
    pub fn reliable(&mut self, frame: &[u8]) -> Bytes {
        let mut copies = Window::default();
        copies.insert(self.next);
        self.pending.push((copies, frame.to_vec()));
        self.seal(frame)
    }

    /// Retransmit the oldest unacknowledged frame with a fresh packet number.
    pub fn retry(&mut self) -> Option<Bytes> {
        let (copies, frame) = self.pending.first_mut()?;
        copies.insert(self.next);
        let frame = frame.clone();
        Some(self.seal(&frame))
    }

    /// Send the single terminal CLOSE.
    pub fn close(&mut self, code: u16) -> Bytes {
        let packet = self.seal(&[&[2][..], &code.to_be_bytes()].concat());
        self.closed = true;
        packet
    }

    /// Drop unauthenticated datagrams and end the session on invalid frames.
    pub fn receive(&mut self, now: Duration, packet: &[u8]) -> Option<Delivery> {
        if self.closed || !(23..=MTU).contains(&packet.len()) || packet[1..5] != PREFIX[4..8] {
            return None;
        }
        let short = match packet[0] {
            0x40 => false,
            0x41 => true,
            _ => return None,
        };
        let mut body = &packet[5..];
        let pn = number(&mut body, short, self.packets.expected())?;
        if pn >= 1 << 62 || !self.packets.fresh(pn) {
            return None;
        }
        let epoch = pn / EPOCH;
        let next = (epoch == self.rx.epoch + 1).then(|| self.rx.next());
        let traffic = if epoch == self.rx.epoch {
            &self.rx
        } else if let Some(key) = &next {
            key
        } else {
            let (old, until) = self.previous.as_ref()?;
            if epoch != old.epoch || now >= *until {
                return None;
            }
            old
        };
        let (key, nonce) = traffic.cipher(pn);
        let aad = aead::Aad::from(&packet[..packet.len() - body.len()]);
        let mut buf = body.to_vec();
        let plain = key.open_in_place(nonce, aad, &mut buf).ok()?;
        if let Some(next) = next {
            let old = std::mem::replace(&mut self.rx, next);
            self.previous = Some((old, now.saturating_add(Duration::from_secs(3))));
        }
        self.packets.insert(pn);
        let result = self.frames(pn, plain, self.packets.expected() - pn > 32);
        self.closed = result.as_ref().is_none_or(|r| r.close.is_some());
        result
    }

    fn frames(&mut self, pn: u64, mut input: &[u8], outdated: bool) -> Option<Delivery> {
        let mut out = Delivery::default();
        let mut small = Bytes::new();
        while !input.is_empty() {
            let start = input;
            let [kind] = take(&mut input)?;
            match kind {
                1 | 6 => out.ack = true,
                2 => {
                    out.close = Some(u16::from_be_bytes(take(&mut input)?));
                    break;
                }
                9 => drop(take::<3>(&mut input)?),
                0x40..=0x47 => self.read_ack(kind, &mut input, outdated)?,
                0x10..=0x3f | 0x50..=0x6f => {
                    out.ack = true;
                    out.data += 1;
                    let covered = self.channels.receive(kind, &mut input, &mut out.messages)?;
                    let frame = &start[..start.len() - input.len()];
                    if covered && small.len() + frame.len() <= SYMBOL {
                        small.extend(frame);
                    }
                }
                4 => out.challenge = Some(take(&mut input)?),
                7 => {
                    out.ack = true;
                    self.sums.read(pn, &mut input)?;
                }
                8 => self.read_rebuilt(&mut input)?,
                _ => return None,
            }
        }
        self.sums.keep(pn, &small);
        for (pn, frames) in self.sums.solve()? {
            let mut input = &frames[..];
            while !input.is_empty() {
                let [kind @ (0x10..=0x3f | 0x50..=0x6f)] = take(&mut input)? else {
                    return None;
                };
                self.channels.receive(kind, &mut input, &mut out.messages)?;
            }
            self.rebuilt.push(pn);
            out.rebuilt.push(pn);
        }
        Some(out)
    }

    /// The peer rebuilt these packets, so what they carried needs no repeat.
    fn read_rebuilt(&mut self, input: &mut &[u8]) -> Option<()> {
        let low = u16::from_be_bytes(take(input)?);
        let bitmap = u16::from_be_bytes(take(input)?);
        let last = self.next.checked_sub(1)?;
        let newest = last.checked_sub(u64::from((last as u16).wrapping_sub(low)))?;
        self.pending.retain(|(copies, _)| {
            !(0..16).any(|i| {
                let pn = newest.checked_sub(i);
                bitmap & (1 << i) != 0 && pn.is_some_and(|pn| copies.0.contains(&pn))
            })
        });
        Some(())
    }

    fn read_ack(&mut self, kind: u8, input: &mut &[u8], outdated: bool) -> Option<()> {
        let long = kind >= 0x44;
        let low = if long {
            u32::from_be_bytes(take(input)?) as u64
        } else {
            u16::from_be_bytes(take(input)?) as u64
        };
        let mut words = [0u64; 4];
        if long {
            take::<5>(input)?;
            for word in &mut words[..=usize::from(kind - 0x44)] {
                *word = u64::from_be_bytes(take(input)?);
            }
        } else {
            take::<2>(input)?;
            let (bitmap, rest) = input.split_at_checked(1 << (kind - 0x40))?;
            *input = rest;
            for (i, &b) in bitmap.iter().enumerate() {
                words[0] |= u64::from(b) << (i * 8);
            }
        }
        if !long && outdated {
            return Some(());
        }
        let mask = if long {
            u32::MAX as u64
        } else {
            u16::MAX as u64
        };
        let latest = |end: u64| {
            let last = end.checked_sub(1)?;
            last.checked_sub(last.wrapping_sub(low) & mask)
        };
        let mut high = latest(self.next)?;
        if !long && self.gap.contains(&high) {
            high = latest(self.gap.start)?;
        }
        if words[0] & 1 == 0 {
            return None;
        }
        self.confirmed = self.confirmed.max(high + 1);
        self.pending.retain(|(copies, _)| {
            !copies.0.range(high.saturating_sub(255)..=high).any(|&pn| {
                let i = (high - pn) as usize;
                words[i / 64] & (1 << (i % 64)) != 0
            })
        });
        Some(())
    }
}

#[test]
fn bounded_frames() {
    let mut client = Client::default();
    for bad in [
        &[0x39, 3, 0, 0, 0xff, 0xff][..],
        &[0x19, 1, 0, 0, 0x80],
        &[0x29, 2, 0, 0, 2, 1],
        &[0x38, 3, 0, 64],
        &[0x38, 0, 0, 0],
        // Mode and channel disagree.
        &[0x19, 4, 0, 0],
        // Fragment index past the count, a short fragment that is not the last.
        &[0x1a, 1, 0, 0, 0, 0, 0, 2, 0, 2],
        &[0x1a, 1, 0, 0, 0, 0, 0, 0, 0, 2, 7],
        // A half of a segment that is small enough to travel whole.
        &[0x3c, 3, 0, 0, 0, 4, 96],
        &[0x40, 0, 0, 0, 0],
    ] {
        assert!(client.frames(0, bad, false).is_none());
    }
    let mut data = vec![0x19, 1, 0, 0, 0x80, 128];
    data.extend([7; 128]);
    data.extend([0x28, 2, 0, 1, 9]);
    assert_eq!(
        client.frames(0, &data, false).unwrap().messages,
        [(1, vec![7; 128]), (2, vec![9])]
    );
    assert!(client.frames(0, &data, false).unwrap().messages.is_empty());
    assert!(
        client
            .frames(0, &[0x28, 2, 0, 0, 8], false)
            .unwrap()
            .messages
            .is_empty()
    );
}

#[test]
fn ack_holes_and_truncation() {
    let mut client = Client::default();
    client.send(3, b"first");
    client.seal(&[1]);
    assert!(
        client
            .frames(0, &[3, 0, 0, 0, 1, 0, 0, 0, 0, 255], false)
            .is_none()
    );
    let mut window = Window::default();
    window.insert(1);
    for long in [false, true] {
        let frame = window.ack(long).unwrap();
        for n in 1..frame.len() {
            assert!(client.frames(0, &frame[..n], false).is_none());
        }
        assert!(!client.frames(0, &frame, false).unwrap().ack);
        assert!(client.pending.len() == 1);
    }
    client.retry().unwrap();
    window.insert(0);
    client.frames(0, &window.ack(true).unwrap(), false).unwrap();
    assert!(client.pending.is_empty());
}

#[test]
fn data_vectors() {
    let (split, hash, packets) = crate::vectors::packets();
    let mut tx = Client {
        server: *b"test",
        tx: Traffic::new(&split, &hash),
        ..Client::default()
    };
    let mut rx = Client {
        rx: Traffic::new(&split, &hash),
        // The last packet acknowledges numbers 9 and 0.
        next: 10,
        pending: vec![(Window(BTreeSet::from([0])), vec![])],
        ..Client::default()
    };
    for p in packets {
        if p.pn == EPOCH {
            tx.rotate();
        }
        assert_eq!(tx.next, p.pn);
        assert_eq!(tx.seal(&p.frames), p.wire);
        for i in 0..p.wire.len() {
            let mut bad = p.wire.clone();
            bad[i] ^= 1;
            assert!(rx.receive(Duration::ZERO, &bad).is_none());
            assert!(rx.receive(Duration::ZERO, &p.wire[..i]).is_none());
        }
        let got = rx.receive(Duration::ZERO, &p.wire).unwrap();
        match p.pn {
            0 => assert!(got.ack),
            1 => assert_eq!(got.messages, [(1, vec![0xaa]), (3, vec![0xbb])]),
            EPOCH => {
                assert_eq!(got.close, Some(0x1234));
                assert!(rx.pending.is_empty());
            }
            _ => panic!("unexpected vector"),
        }
    }
}

#[test]
fn counter_boundaries() {
    let mut w = Window::default();
    w.insert(960);
    assert!(w.fresh(1));
    assert!(!w.fresh(0));
    assert_eq!(number(&mut &[0, 0][..], true, 65535), Some(65536));
    assert_eq!(number(&mut &[0, 0][..], true, 32768), Some(0));
    assert_eq!(
        number(&mut &[0; 4][..], false, u32::MAX.into()),
        Some(1 << 32)
    );

    let mut c = Client::default();
    c.seal(&[1]);
    c.send(3, b"old");
    c.rotate();
    c.seal(&[1]);
    let ack = [0x40, 0, 1, 0, 0, 1];
    c.frames(0, &ack, true).unwrap();
    assert!(c.pending.len() == 1);
    c.frames(0, &ack, false).unwrap();
    assert!(c.pending.is_empty());
    assert_eq!(c.confirmed, 2);
}
