//! What the blocking driver does by itself when the server falls silent.
use std::{
    net::{SocketAddr, UdpSocket},
    thread,
    time::{Duration, Instant},
};
use velark_native::{net::Socket, *};
const MS: Duration = Duration::from_millis(1);
fn any() -> SocketAddr {
    ([127, 0, 0, 1], 0).into()
}
fn ch() -> Vec<ChannelConfig> {
    vec![ChannelConfig::reliable(1)]
}
/// Echo server for `life`.
fn server(life: Duration) -> (SocketAddr, PublicKey, Config) {
    let (c, s) = (Identity::generate().unwrap(), Identity::generate().unwrap());
    let key = s.public();
    let mut so = Socket::listen(any(), Config::new(s, ch()).allow(c.public())).unwrap();
    let at = so.local_addr().unwrap();
    thread::spawn(move || {
        let t = Instant::now();
        while t.elapsed() < life {
            let mut got = vec![];
            so.poll(MS * 5, |e| {
                if let Event::Message { conn, payload, .. } = e {
                    got.push((conn, payload.to_vec()))
                }
            })
            .unwrap();
            for (c, m) in got {
                let _ = so.send(c, 1, &m);
            }
        }
    });
    (at, key, Config::new(c, ch()))
}
fn echo(c: &mut Socket, id: ConnId, limit: Duration) -> bool {
    c.send(id, 1, b"x").unwrap();
    let (t, mut done) = (Instant::now(), false);
    while !done && t.elapsed() < limit {
        c.poll(MS * 5, |e| done |= matches!(e, Event::Message { .. }))
            .unwrap();
    }
    done
}
/// NAT-like relay. Client datagrams are dropped between `from` and `to` after the first RESPONSE.
fn relay(server: SocketAddr, outage: Duration) -> SocketAddr {
    let front = UdpSocket::bind(any()).unwrap();
    front.set_nonblocking(true).unwrap();
    let at = front.local_addr().unwrap();
    thread::spawn(move || {
        let mut flows: Vec<(SocketAddr, UdpSocket)> = vec![];
        let (mut buf, mut since) = ([0; 9000], None::<Instant>);
        loop {
            while let Ok((n, from)) = front.recv_from(&mut buf) {
                if since.is_some_and(|t| t.elapsed() < outage) {
                    continue;
                }
                if !flows.iter().any(|f| f.0 == from) {
                    let u = UdpSocket::bind(any()).unwrap();
                    u.set_nonblocking(true).unwrap();
                    flows.push((from, u));
                }
                let u = &flows.iter().find(|f| f.0 == from).unwrap().1;
                let _ = u.send_to(&buf[..n], server);
            }
            for (c, u) in &flows {
                while let Ok(n) = u.recv(&mut buf) {
                    if buf[0] == 3 {
                        since.get_or_insert_with(Instant::now);
                    }
                    let _ = front.send_to(&buf[..n], c);
                }
            }
            thread::sleep(MS / 5);
        }
    });
    at
}
#[test]
fn an_outage_right_after_the_handshake_is_survived() {
    for auto in [false, true] {
        let (to, key, config) = server(Duration::from_secs(30));
        let via = relay(to, Duration::from_millis(1500));
        let (mut c, id) = Socket::connect(any(), via, key, config).unwrap();
        if !auto {
            c.set_auto_rebind(None);
        }
        let ok = echo(&mut c, id, Duration::from_secs(12));
        assert!(ok, "auto rebind {auto}");
    }
}
/// Only these systems have a second loopback address without any setup.
#[cfg(any(windows, target_os = "linux"))]
#[test]
fn auto_rebind_stays_on_the_address_the_application_moved_to() {
    let (to, key, config) = server(Duration::from_secs(1));
    let (mut c, id) = Socket::connect(any(), to, key, config).unwrap();
    c.rebind(([127, 0, 0, 2], 0).into()).unwrap();
    assert!(echo(&mut c, id, Duration::from_secs(1)));
    c.set_auto_rebind(Some(MS * 200));
    thread::sleep(MS * 1100);
    echo(&mut c, id, MS * 800);
    assert_eq!(c.local_addr().unwrap().ip().to_string(), "127.0.0.2");
}
#[test]
fn auto_rebind_works_with_a_fixed_port_when_asked() {
    let port = UdpSocket::bind(any()).unwrap().local_addr().unwrap();
    let (to, key, config) = server(Duration::from_secs(1));
    let (mut c, id) = Socket::connect(port, to, key, config).unwrap();
    c.set_auto_rebind(Some(MS * 200));
    thread::sleep(MS * 1100);
    echo(&mut c, id, MS * 1500);
    assert_ne!(c.local_addr().unwrap(), port);
}
/// Windows can drop a datagram that arrives while a receive times out. After a rest both
/// sides wake up on the same tick, which makes that likely.
#[test]
fn a_datagram_arriving_at_a_timeout_is_not_lost() {
    let (to, key, config) = server(Duration::from_secs(30));
    let (mut c, id) = Socket::connect(any(), to, key, config).unwrap();
    for _ in 0..400 {
        let rest = Instant::now();
        while rest.elapsed() < MS * 3 {
            c.poll(MS * 3, |_| {}).unwrap();
        }
        assert!(echo(&mut c, id, Duration::from_secs(5)));
    }
    let stats = c.endpoint().stats(id).unwrap();
    let (lost, sent) = (stats.packets_lost, stats.packets_sent);
    assert!(lost * 50 < sent, "{lost} of {sent} lost");
}
