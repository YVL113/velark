//! Attacks on the handshake limits of a server by a host without any key.
use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};
use velark_native::*;
fn ch() -> Vec<ChannelConfig> {
    vec![ChannelConfig::reliable(2)]
}
fn feed(e: &mut Endpoint, now: Instant, from: SocketAddr, d: &[u8]) -> Option<Vec<u8>> {
    let (mut d, mut out) = (d.to_vec(), [0; MAX_DATAGRAM]);
    e.receive(now, from, &mut d, &mut out, |_| {})
        .map(|n| out[..n].to_vec())
}
fn init(e: &mut Endpoint, now: Instant) -> Vec<u8> {
    let mut out = [0; MAX_DATAGRAM];
    let (n, _) = e.poll_transmit(now, &mut out).unwrap();
    out[..n].to_vec()
}
/// Whether a real client gets a RESPONSE within its five seconds while `attack` runs.
fn real_client(
    server: &mut Endpoint,
    c: &Identity,
    sk: PublicKey,
    start: Instant,
    mut attack: impl FnMut(&mut Endpoint, Instant),
) -> bool {
    let (sa, me): (SocketAddr, SocketAddr) = (
        "192.0.2.9:7".parse().unwrap(),
        "203.0.113.5:5".parse().unwrap(),
    );
    let mut e = Endpoint::new(start, Config::new(c.clone(), ch())).unwrap();
    e.connect(start, sa, sk).unwrap();
    let mut out = [0; MAX_DATAGRAM];
    for ms in (0..5000).step_by(10) {
        let now = start + Duration::from_millis(ms);
        server.on_timeout(now, |_| {});
        attack(server, now);
        e.on_timeout(now, |_| {});
        while let Some((n, _)) = e.poll_transmit(now, &mut out) {
            if let Some(r) = feed(server, now, me, &out[..n]) {
                if r[0] == 3 {
                    return true;
                }
                feed(&mut e, now, sa, &r);
            }
        }
    }
    false
}
/// Fetch a cookie and use it for an INIT that nobody can decrypt.
fn garbage(s: &mut Endpoint, at: Instant, from: SocketAddr, n: u32) {
    let mut g = vec![0x55; 1200];
    g[..4].copy_from_slice(&[1, b'V', b'N', 3]);
    g[8..16].copy_from_slice(&u64::from(n).to_be_bytes());
    g[16..52].fill(0);
    if let Some(r) = feed(s, at, from, &g).filter(|r| r[0] == 2) {
        g[16..52].copy_from_slice(&r[13..49]);
        feed(s, at, from, &g);
    }
}
fn setup() -> (Instant, Identity, PublicKey, Endpoint) {
    let (c, s) = (Identity::generate().unwrap(), Identity::generate().unwrap());
    let now = Instant::now();
    let sk = s.public();
    let server = Endpoint::new(now, Config::new(s, ch()).allow(c.public())).unwrap();
    (now, c, sk, server)
}
#[test]
fn baseline() {
    let (now, c, sk, mut server) = setup();
    assert!(real_client(&mut server, &c, sk, now, |_, _| {}));
}
/// Takes neither a key nor a recording: 300 garbage INITs a second from one real address.
#[test]
fn one_host_with_garbage_cannot_lock_everybody_out() {
    let (now, c, sk, mut server) = setup();
    let from: SocketAddr = "198.51.100.1:1000".parse().unwrap();
    let mut n = 0u32;
    let ok = real_client(&mut server, &c, sk, now, |s, at| {
        for _ in 0..if n == 0 { 250 } else { 3 } {
            n += 1;
            garbage(s, at, from, n);
        }
    });
    assert!(ok, "real client got no RESPONSE in 5 s");
}
/// Every port gets a cookie of its own for the same recording.
#[test]
fn one_recorded_init_cannot_fill_the_half_open_table() {
    let (now, c, sk, mut server) = setup();
    let mut e = Endpoint::new(now, Config::new(c.clone(), ch())).unwrap();
    e.connect(now, "192.0.2.9:7".parse().unwrap(), sk).unwrap();
    let rec = init(&mut e, now);
    let ok = real_client(&mut server, &c, sk, now, |s, at| {
        for port in 1000..1064u16 {
            if s.sessions() >= 64 {
                break;
            }
            let from = SocketAddr::from(([198, 51, 100, 1], port));
            if let Some(r) = feed(s, at, from, &rec).filter(|r| r[0] == 2) {
                let mut again = rec.clone();
                again[16..52].copy_from_slice(&r[13..49]);
                feed(s, at, from, &again);
            }
        }
    });
    assert!(ok, "real client got no RESPONSE in 5 s");
}

/// Clients of one IPv6 network share an allowance, and IPv4 ones on such a socket do not.
#[test]
fn an_ipv6_network_counts_as_one_host() {
    let flood = |address: fn(u16) -> String| {
        let (now, c, sk, mut server) = setup();
        let mut n = 0u32;
        real_client(&mut server, &c, sk, now, |s, at| {
            // Enough to use up what a new second allows before the client tries again.
            for _ in 0..if n == 0 { 250 } else { 30 } {
                n += 1;
                let from: SocketAddr = address(n as u16).parse().unwrap();
                garbage(s, at, from, n);
            }
        })
    };
    assert!(flood(|n| format!("[2001:db8::{n:x}]:9")));
    assert!(!flood(|n| format!(
        "[::ffff:10.0.{}.{}]:9",
        n >> 8,
        n & 255
    )));
}
