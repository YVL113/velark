use velark::tls::*;
#[test]
fn invalid_roots() {
    assert!(trust(vec![]).is_err());
    assert!(trust(vec![vec![1, 2].into()]).is_err());
}
mod common;
use common::identity;
#[test]
fn bad_key() {
    let mut id = identity();
    id.key = identity().key;
    let roots = identity().chain;
    assert!(client(id, roots.clone()).is_err());
    let mut id = identity();
    id.key = identity().key;
    assert!(server(id, roots).is_err());
}
use velark::transport::{Client, Listener};
fn endpoints() -> (Client, Listener) {
    let c = identity();
    let s = identity();
    let cr = c.chain.clone();
    let sr = s.chain.clone();
    let addr = "127.0.0.1:0".parse().unwrap();
    (
        Client::bind(addr, c, sr).unwrap(),
        Listener::bind(addr, s, cr).unwrap(),
    )
}
#[tokio::test]
async fn loopback() {
    let (c, s) = endpoints();
    let (a, b) = tokio::join!(
        c.connect(s.local_addr().unwrap(), "localhost"),
        tokio::time::timeout(std::time::Duration::from_secs(8), s.accept())
    );
    let a = a.unwrap();
    let b = b.unwrap().unwrap();
    assert!(a.max_datagram_size().is_some() && b.peer_identity().is_some());
}
/// Forwards packets between one client and `server`, each after `delay`. If the client falls
/// `silent`, the handshake never ends.
async fn relay(
    server: std::net::SocketAddr,
    delay: std::time::Duration,
    silent: bool,
) -> std::net::SocketAddr {
    let outside = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let inside = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = outside.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut a, mut b) = ([0; 2048], [0; 2048]);
        let (mut client, mut answers) = (addr, 0);
        loop {
            tokio::select! {
                Ok((n, from)) = outside.recv_from(&mut a) => {
                    client = from;
                    tokio::time::sleep(delay).await;
                    inside.send_to(&a[..n], server).await.unwrap();
                }
                Ok((n, _)) = inside.recv_from(&mut b) => {
                    answers += 1;
                    // The first one asks the client to prove its address.
                    if !silent || answers == 1 {
                        outside.send_to(&b[..n], client).await.unwrap();
                    }
                }
            }
        }
    });
    addr
}
#[tokio::test]
async fn a_silent_client_does_not_hold_up_others() {
    let (c, s) = endpoints();
    let (c, s) = (std::sync::Arc::new(c), std::sync::Arc::new(s));
    let addr = s.local_addr().unwrap();
    let nowhere = relay(addr, std::time::Duration::ZERO, true).await;
    let (silent, listener) = (c.clone(), s.clone());
    tokio::spawn(async move { silent.connect(nowhere, "localhost").await });
    let accepting = tokio::spawn(async move { listener.accept().await });
    while s.open_connections() == 0 {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let waiting =
        async { tokio::time::timeout(std::time::Duration::from_secs(2), accepting).await };
    let (a, b) = tokio::join!(c.connect(addr, "localhost"), waiting);
    assert!(a.is_ok(), "{a:?}");
    assert!(b.expect("held up").unwrap().is_ok());
}
/// An application that also does something else now and then.
#[tokio::test]
async fn a_handshake_outlives_the_wait_for_it() {
    let (c, s) = endpoints();
    let slow = relay(
        s.local_addr().unwrap(),
        std::time::Duration::from_millis(60),
        false,
    )
    .await;
    let connecting = tokio::spawn(async move { c.connect(slow, "localhost").await });
    let end = tokio::time::Instant::now() + std::time::Duration::from_secs(4);
    while s
        .accept_until(tokio::time::Instant::now() + std::time::Duration::from_millis(20))
        .await
        .is_err()
    {
        assert!(tokio::time::Instant::now() < end, "never let in");
    }
    assert!(connecting.await.unwrap().is_ok());
}
#[tokio::test]
async fn wrong_name() {
    let (c, s) = endpoints();
    let (a, _) = tokio::join!(
        c.connect(s.local_addr().unwrap(), "wrong.invalid"),
        tokio::time::timeout(std::time::Duration::from_secs(7), s.accept())
    );
    assert!(a.is_err());
}
#[tokio::test]
async fn wrong_client() {
    let addr = "127.0.0.1:0".parse().unwrap();
    let id = identity();
    let c = Client::bind(addr, identity(), id.chain.clone()).unwrap();
    let s = Listener::bind(addr, id, identity().chain).unwrap();
    let (_, b) = tokio::join!(
        c.connect(s.local_addr().unwrap(), "localhost"),
        tokio::time::timeout(std::time::Duration::from_secs(7), s.accept())
    );
    assert!(b.unwrap().is_err());
}
#[tokio::test]
async fn leaf() {
    let addr = "127.0.0.1:0".parse().unwrap();
    let a = identity();
    let b = identity();
    let ac = a.chain.clone();
    let bc = b.chain.clone();
    let c = Client::bind(addr, a, bc.clone()).unwrap();
    let s = Listener::bind(addr, b, ac.clone()).unwrap();
    let (x, y) = tokio::join!(
        c.connect(s.local_addr().unwrap(), "localhost"),
        tokio::time::timeout(std::time::Duration::from_secs(8), s.accept())
    );
    assert_eq!(
        velark::transport::peer_leaf(&x.unwrap()),
        Some(bc[0].clone())
    );
    assert_eq!(
        velark::transport::peer_leaf(&y.unwrap().unwrap()),
        Some(ac[0].clone())
    );
}
async fn pair() -> (Client, Listener, quinn::Connection, quinn::Connection) {
    let (c, s) = endpoints();
    let (a, b) = tokio::join!(
        c.connect(s.local_addr().unwrap(), "localhost"),
        tokio::time::timeout(std::time::Duration::from_secs(8), s.accept())
    );
    (c, s, a.unwrap(), b.unwrap().unwrap())
}
#[tokio::test]
async fn capacity() {
    let (_c, _s, a, _b) = pair().await;
    let n = velark::session::payload_limit(&a).unwrap();
    assert!(n > 0);
    assert!(velark::session::check_size(&a, n).is_ok());
    assert!(velark::session::check_size(&a, n + 1).is_err());
}
use velark::{
    session::Sender,
    wire::{Frame, Mode},
};
#[tokio::test]
async fn framed() {
    let (_c, _s, a, b) = pair().await;
    let mut tx = Sender::new(a);
    let h = tx.send(4, Mode::Latest, b"pos").unwrap();
    let raw = tokio::time::timeout(std::time::Duration::from_secs(2), b.read_datagram())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        Frame::parse(&raw).unwrap(),
        Frame {
            header: h,
            payload: b"pos"
        }
    );
}
use velark::session::{Event, split};
#[tokio::test]
async fn transfer() {
    let (_c, _s, a, b) = pair().await;
    let (mut tx, _) = split(a);
    let (_, mut rx) = split(b);
    tx.send(1, Mode::Unordered, b"audio").unwrap();
    let event = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(event,Event::Data(m) if m.payload==b"audio"[..]));
    assert_eq!((rx.delivery().accepted, rx.delivery().bytes), (1, 5));
}
#[tokio::test]
async fn malformed_then_valid() {
    let (_c, _s, a, b) = pair().await;
    let (_, mut rx) = split(b);
    a.send_datagram(vec![17, 0].into()).unwrap();
    let limit = std::time::Duration::from_secs(2);
    assert!(matches!(
        tokio::time::timeout(limit, rx.recv())
            .await
            .unwrap()
            .unwrap(),
        Event::Malformed(_)
    ));
    let mut tx = Sender::new(a);
    tx.send(0, Mode::Latest, b"ok").unwrap();
    assert!(matches!(
        tokio::time::timeout(limit, rx.recv())
            .await
            .unwrap()
            .unwrap(),
        Event::Data(_)
    ));
}
#[tokio::test]
async fn expiry() {
    let (_c, _s, a, _b) = pair().await;
    let mut tx = Sender::new(a);
    assert!(
        tx.send_until(3, Mode::Latest, b"late", tokio::time::Instant::now())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(tx.send(3, Mode::Latest, b"new").unwrap().sequence, 0);
}
#[tokio::test]
async fn shutdown() {
    let (_c, _s, a, b) = pair().await;
    let (_, mut rx) = split(b);
    a.close(0u32.into(), b"done");
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .is_err()
    );
}
#[tokio::test]
async fn queued() {
    use velark::queue::*;
    let (_c, _s, a, b) = pair().await;
    let (mut tx, _) = split(a);
    let (_, mut rx) = split(b);
    let mut q = Queue::new(1, 8);
    let now = std::time::Instant::now();
    for v in [b"old", b"new"] {
        q.push(
            Pending::new(
                0,
                Mode::Latest,
                Priority::Interactive,
                now + std::time::Duration::from_secs(2),
                v,
            )
            .unwrap(),
            now,
        );
    }
    tx.send_pending(q.pop(now).unwrap()).await.unwrap().unwrap();
    let event = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(event,Event::Data(m) if m.payload==b"new"[..]));
}
#[tokio::test]
async fn media() {
    use velark::media::*;
    let (_c, _s, a, b) = pair().await;
    let (mut tx, _) = split(a);
    let (_, mut rx) = split(b);
    let ttl = std::time::Duration::from_secs(2);
    assert!(
        tx.send_media(5, 8, 120, &[7; 1600], tokio::time::Instant::now() + ttl)
            .await
            .unwrap()
    );
    let mut r = Reassembler::new(ttl);
    let mut out = None;
    for _ in 0..2 {
        let Event::Data(m) = tokio::time::timeout(ttl, rx.recv()).await.unwrap().unwrap() else {
            panic!()
        };
        out = r.push(Chunk::parse(&m.payload).unwrap(), std::time::Instant::now());
    }
    assert_eq!(out.unwrap().data, [7; 1600]);
}
#[tokio::test]
async fn uni() {
    let (_c, _s, a, b) = pair().await;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        let mut t = a.open_uni().await.unwrap();
        t.write_all(b"control").await.unwrap();
        t.finish().unwrap();
        let mut r = b.accept_uni().await.unwrap();
        assert_eq!(r.read_to_end(10).await.unwrap(), b"control");
    })
    .await
    .unwrap();
}
use velark::control::Writer;
#[tokio::test]
async fn send_record() {
    let (_c, _s, a, b) = pair().await;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        let mut tx = Writer::open(&a, 3).await.unwrap();
        tx.send(b"ok").await.unwrap();
        tx.finish().unwrap();
        assert_eq!(
            b.accept_uni().await.unwrap().read_to_end(10).await.unwrap(),
            [3, 0, 2, 111, 107]
        );
    })
    .await
    .unwrap();
}
use velark::control::Reader;
#[tokio::test]
async fn ordered() {
    let (_c, _s, a, b) = pair().await;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        let mut tx = Writer::open(&a, 7).await.unwrap();
        for v in [b"A".as_slice(), b"", b"B"] {
            tx.send(v).await.unwrap()
        }
        tx.finish().unwrap();
        let mut r = Reader::accept(&b).await.unwrap();
        assert_eq!(r.channel(), 7);
        for v in [b"A".as_slice(), b"", b"B"] {
            assert_eq!(r.recv().await.unwrap().unwrap(), v)
        }
        assert!(r.recv().await.unwrap().is_none());
    })
    .await
    .unwrap();
}
#[tokio::test]
async fn truncated() {
    let (_c, _s, a, b) = pair().await;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        for bad in [vec![1, 0], vec![1, 0, 10, 1], vec![1, 255, 255]] {
            let mut s = a.open_uni().await.unwrap();
            s.write_all(&bad).await.unwrap();
            s.finish().unwrap();
            let mut r = Reader::accept(&b).await.unwrap();
            assert!(r.recv().await.is_err());
            assert!(r.recv().await.is_err());
        }
        let mut t = Writer::open(&a, 2).await.unwrap();
        t.send(b"live").await.unwrap();
        assert_eq!(
            Reader::accept(&b)
                .await
                .unwrap()
                .recv()
                .await
                .unwrap()
                .unwrap(),
            b"live"
        );
    })
    .await
    .unwrap();
}
#[tokio::test]
async fn stalled() {
    let (_c, _s, a, b) = pair().await;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        let mut s = a.open_uni().await.unwrap();
        s.write_all(&[9, 0, 10]).await.unwrap();
        let mut r = Reader::accept(&b).await.unwrap();
        assert!(
            r.recv_until(tokio::time::Instant::now() + std::time::Duration::from_millis(20))
                .await
                .is_err()
        );
        assert!(r.recv().await.is_err());
        drop(s);
    })
    .await
    .unwrap();
}
/// A receiver that reads nothing for a while. Records and labels here fill its window
/// of 64 KiB to the last byte, so not a single byte of the next record gets out.
#[tokio::test]
async fn abandoned_record_is_no_orderly_end() {
    let (_c, _s, a, b) = pair().await;
    for goes_on in [true, false] {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut tx = Writer::open(&a, 1).await.unwrap();
            for len in [16384, 16384, 16384, 16375] {
                tx.send(&vec![7; len]).await.unwrap();
            }
            let soon = tokio::time::Instant::now() + std::time::Duration::from_millis(50);
            assert!(tx.send_until(b"late", soon).await.is_err());
            if goes_on {
                let mut rx = Reader::accept(&b).await.unwrap();
                for _ in 0..4 {
                    assert!(rx.recv().await.unwrap().is_some());
                }
                tx.send(b"next").await.unwrap();
                tx.finish().unwrap();
                assert_eq!(rx.recv().await.unwrap().unwrap(), b"next");
                assert!(rx.recv().await.unwrap().is_none());
            } else {
                drop(tx);
                let mut rx = Reader::accept(&b).await.unwrap();
                while let Ok(record) = rx.recv().await {
                    assert!(
                        record.is_some(),
                        "a record is missing, but the end looks fine"
                    );
                }
            }
        })
        .await
        .unwrap();
    }
}
#[tokio::test]
async fn independent() {
    let (_c, _s, a, b) = pair().await;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        let low = Writer::open(&a, 1).await.unwrap();
        low.set_priority(-2).unwrap();
        let mut high = Writer::open(&a, 2).await.unwrap();
        high.set_priority(3).unwrap();
        high.send(b"go").await.unwrap();
        let _slow = Reader::accept(&b).await.unwrap();
        let mut fast = Reader::accept(&b).await.unwrap();
        assert_eq!(fast.channel(), 2);
        assert_eq!(fast.recv().await.unwrap().unwrap(), b"go");
        drop(low);
    })
    .await
    .unwrap();
}
#[tokio::test]
async fn absent_stream() {
    let (_c, _s, _a, b) = pair().await;
    assert!(
        Reader::accept_until(
            &b,
            tokio::time::Instant::now() + std::time::Duration::from_millis(10)
        )
        .await
        .is_err()
    );
}
#[tokio::test]
async fn mixed() {
    let (_c, _s, a, b) = pair().await;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        let mut s = a.open_uni().await.unwrap();
        s.write_all(&[1, 0, 10]).await.unwrap();
        let _pending = Reader::accept(&b).await.unwrap();
        let mut tx = Sender::new(a);
        let (_, mut rx) = split(b);
        tx.send(1, Mode::Latest, b"input").unwrap();
        assert!(matches!(rx.recv().await.unwrap(),Event::Data(m) if m.payload==b"input"[..]));
    })
    .await
    .unwrap();
}
#[tokio::test]
async fn stats() {
    let (_c, _s, a, _b) = pair().await;
    let p = velark::metrics::Path::snapshot(&a);
    assert!(p.mtu >= 1200 && p.udp_sent_bytes > 0 && p.udp_received_bytes > 0);
}
#[tokio::test]
async fn restricted() {
    let (_c, _s, a, b) = pair().await;
    let mut tx = Sender::new(a);
    let (_, mut rx) = split(b);
    tx.send(4, Mode::Latest, b"ignored").unwrap();
    let event = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        rx.recv_checked(&Default::default()),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(event, Event::Forbidden));
    assert_eq!(rx.delivery().forbidden, 1);
}
#[tokio::test]
async fn tick() {
    use velark::queue::*;
    let (_c, _s, a, _b) = pair().await;
    let mut tx = Sender::new(a);
    let n = std::time::Instant::now();
    let mut q = Queue::new(4, 40);
    let mut p = Pacer::for_datagrams(4000, 2000, n).unwrap();
    for ch in 1..=2 {
        q.push(
            Pending::new(
                ch,
                Mode::Latest,
                Priority::Interactive,
                n + std::time::Duration::from_secs(2),
                b"x",
            )
            .unwrap(),
            n,
        );
    }
    let tick = tx.flush(&mut q, Policy::Priority, &mut p, 1).await.unwrap();
    assert_eq!((tick.sent, q.depth()), (1, 1));
}
/// An application that waits for incoming data and flushes in the same `select!`.
#[tokio::test]
async fn cancelled_flush_keeps_the_item() {
    use velark::queue::{Pacer, Pending, Policy, Priority, Queue};
    let (_c, _s, a, _b) = pair().await;
    let mut tx = Sender::new(a.clone());
    let n = std::time::Instant::now();
    let end = n + std::time::Duration::from_secs(5);
    // Nothing leaves before this task waits for something, so the buffer stays full.
    while a.datagram_send_buffer_space() >= 1000 {
        tx.send(1, Mode::Unordered, &[0; 900]).unwrap();
    }
    let mut q = Queue::new(4, 4000);
    let mut p = Pacer::new(1, 2000, n).unwrap();
    for ch in [2, 3] {
        let item = Pending::new(ch, Mode::Unordered, Priority::Audio, end, &[ch; 1000]);
        q.push(item.unwrap(), n);
    }
    for _ in 0..3 {
        tokio::select! {
            biased;
            _ = tx.flush(&mut q, Policy::Priority, &mut p, 1) => panic!("the buffer is full"),
            () = std::future::ready(()) => {}
        }
        assert_eq!((q.depth(), q.bytes()), (2, 2000));
    }
    let tick = tx.flush(&mut q, Policy::Priority, &mut p, 1).await.unwrap();
    assert_eq!((tick.sent, q.depth()), (1, 1));
    assert_eq!(q.pop(n).unwrap().channel, 3);
}
#[tokio::test]
async fn expired_media() {
    let (_c, _s, a, _b) = pair().await;
    let mut tx = Sender::new(a);
    assert!(
        !tx.send_media(6, 1, 1, &[0; 2000], tokio::time::Instant::now())
            .await
            .unwrap()
    );
    assert_eq!(tx.send(6, Mode::Unordered, b"a").unwrap().sequence, 0);
}
#[tokio::test]
async fn anonymous() {
    use quinn::{crypto::rustls::QuicClientConfig, rustls};
    use std::sync::Arc;
    let addr = "127.0.0.1:0".parse().unwrap();
    let id = identity();
    let roots = trust(id.chain.clone()).unwrap();
    let listener = Listener::bind(addr, id, identity().chain).unwrap();
    #[allow(
        deprecated,
        reason = "Match the Termux ring provider used by the library"
    )]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"velark/1".to_vec()];
    let config = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls).unwrap()));
    let client = quinn::Endpoint::client(addr).unwrap();
    let connect = client
        .connect_with(config, listener.local_addr().unwrap(), "localhost")
        .unwrap();
    let (_, accepted) = tokio::time::timeout(std::time::Duration::from_secs(7), async {
        tokio::join!(connect, listener.accept())
    })
    .await
    .unwrap();
    assert!(accepted.is_err());
}
#[tokio::test]
async fn outbound_deadlines() {
    let (_c, _s, a, b) = pair().await;
    let now = tokio::time::Instant::now();
    let end = now + std::time::Duration::from_secs(3);
    assert!(Writer::open_until(&a, 1, now).await.is_err());
    let mut writer = Writer::open_until(&a, 2, end).await.unwrap();
    assert!(writer.send_until(b"late", now).await.is_err());
    writer.send_until(b"ok", end).await.unwrap();
    let mut r = Reader::accept_until(&b, end).await.unwrap();
    assert_eq!(r.channel(), 2);
    assert_eq!(r.recv_until(end).await.unwrap().unwrap(), b"ok");
}

mod pins {
    use super::*;
    use tokio::time::{Duration, timeout};
    use velark::transport::PeerAllowlist;

    #[derive(Clone, Copy)]
    enum Selection {
        Empty,
        Other,
        Rotating,
    }
    fn pins(choice: Selection, peer: &Identity) -> PeerAllowlist {
        match choice {
            Selection::Empty => PeerAllowlist::default(),
            Selection::Other => PeerAllowlist::new(identity().chain),
            Selection::Rotating => {
                PeerAllowlist::new(vec![identity().chain.remove(0), peer.chain[0].clone()])
            }
        }
    }
    async fn dial(
        server: Selection,
        client: Selection,
        name: &str,
        trust_server: bool,
    ) -> (
        Result<quinn::Connection, Error>,
        Result<quinn::Connection, Error>,
    ) {
        let addr = "127.0.0.1:0".parse().unwrap();
        let a = identity();
        let b = identity();
        let allowed_clients = pins(client, &a);
        let allowed_servers = pins(server, &b);
        let cr = a.chain.clone();
        let sr = if trust_server {
            b.chain.clone()
        } else {
            identity().chain
        };
        let c = Client::bind_pinned(addr, a, sr, allowed_servers).unwrap();
        let s = Listener::bind_pinned(addr, b, cr, allowed_clients).unwrap();
        timeout(Duration::from_secs(7), async {
            tokio::join!(c.connect(s.local_addr().unwrap(), name), s.accept())
        })
        .await
        .unwrap()
    }
    use Selection::*;
    #[tokio::test]
    async fn rotation_accepts_second_leaf() {
        let (a, b) = dial(Rotating, Rotating, "localhost", true).await;
        assert!(a.is_ok() && b.is_ok());
    }
    #[tokio::test]
    async fn trusted_but_unlisted_server_is_rejected() {
        for list in [Other, Empty] {
            let (a, _) = dial(list, Rotating, "localhost", true).await;
            assert_eq!(a.unwrap_err().to_string(), "session rejected");
        }
    }
    #[tokio::test]
    async fn trusted_but_unlisted_client_is_rejected() {
        for list in [Other, Empty] {
            let (_, b) = dial(Rotating, list, "localhost", true).await;
            assert_eq!(b.unwrap_err().to_string(), "session rejected");
        }
    }
    #[tokio::test]
    async fn listed_leaf_cannot_bypass_tls() {
        assert!(
            dial(Rotating, Rotating, "wrong.invalid", true)
                .await
                .0
                .is_err()
        );
        assert!(
            dial(Rotating, Rotating, "localhost", false)
                .await
                .0
                .is_err()
        );
    }
}

mod control_policy {
    use super::*;
    use tokio::time::{Duration, Instant};
    use velark::control::{ControlPolicy, MAX_RECORD, StreamLimits};
    fn end() -> Instant {
        Instant::now() + Duration::from_secs(3)
    }
    fn policy() -> ControlPolicy {
        let mut p = ControlPolicy::default();
        p.allow(255, StreamLimits::new(4, 6, 3).unwrap());
        p
    }
    #[test]
    fn rejects_invalid_budgets() {
        assert!(StreamLimits::new(MAX_RECORD + 1, 100, 1).is_none());
        assert!(StreamLimits::new(1, 1, 0).is_none());
        assert!(StreamLimits::new(0, 0, 1).is_some());
    }
    #[tokio::test]
    async fn denial_is_scoped_to_one_stream() {
        let (_c, _s, a, b) = pair().await;
        let mut p = ControlPolicy::default();
        for id in [0, 255] {
            let _tx = Writer::open_until(&a, id, end()).await.unwrap();
            let error = p.accept_until(&b, end()).await.err().unwrap();
            assert_eq!(error.to_string(), "control channel denied");
            p = policy();
            p.deny(255);
        }
        let mut tx = Writer::open_until(&a, 255, end()).await.unwrap();
        tx.send_until(b"ok", end()).await.unwrap();
        let mut rx = policy().accept_until(&b, end()).await.unwrap();
        assert_eq!(rx.recv_until(end()).await.unwrap().unwrap(), b"ok");
    }
    #[tokio::test]
    async fn reject_over_limit_length_before_body() {
        let (_c, _s, a, b) = pair().await;
        let mut raw = a.open_uni().await.unwrap();
        raw.write_all(&[255, 0, 5]).await.unwrap();
        let mut reader = policy().accept_until(&b, end()).await.unwrap();
        let error = reader.recv_until(end()).await.unwrap_err();
        assert_eq!(error.to_string(), "control stream limit exceeded");
        assert_eq!(
            reader.recv().await.unwrap_err().to_string(),
            "reader closed"
        );
    }
    #[tokio::test]
    async fn byte_budget_survives_mixed_receive_methods() {
        let (_c, _s, a, b) = pair().await;
        let mut tx = Writer::open_until(&a, 255, end()).await.unwrap();
        for body in [b"1234".as_slice(), b"56", b"7"] {
            tx.send_until(body, end()).await.unwrap();
        }
        let mut r = policy().accept_until(&b, end()).await.unwrap();
        assert_eq!(
            tokio::time::timeout_at(end(), r.recv())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            b"1234"
        );
        assert_eq!(r.recv_until(end()).await.unwrap().unwrap(), b"56");
        assert_eq!(
            r.recv_until(end()).await.unwrap_err().to_string(),
            "control stream limit exceeded"
        );
    }
    #[tokio::test]
    async fn empty_records_consume_slots() {
        let (_c, _s, a, b) = pair().await;
        let mut tx = Writer::open_until(&a, 255, end()).await.unwrap();
        for _ in 0..4 {
            tx.send_until(b"", end()).await.unwrap();
        }
        let mut r = policy().accept_until(&b, end()).await.unwrap();
        for _ in 0..3 {
            assert!(r.recv_until(end()).await.unwrap().unwrap().is_empty())
        }
        assert_eq!(
            r.recv_until(end()).await.unwrap_err().to_string(),
            "control stream limit exceeded"
        );
    }
}

mod capacity_guard {
    use super::*;
    use tokio::time::{Duration, Instant, timeout};
    use velark::transport::AtCapacity;

    #[tokio::test]
    async fn concurrent_accepts_share_a_limit() {
        let (c, s) = endpoints();
        let s = s.with_connection_limit(1.try_into().unwrap());
        let addr = s.local_addr().unwrap();
        let (a, b, x, y) = timeout(Duration::from_secs(8), async {
            tokio::join!(
                c.connect(addr, "localhost"),
                c.connect(addr, "localhost"),
                s.accept(),
                s.accept()
            )
        })
        .await
        .unwrap();
        assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
        let rejected = match (x.as_ref(), y.as_ref()) {
            (Ok(_), Err(e)) | (Err(e), Ok(_)) => e,
            _ => panic!("expected one accepted peer"),
        };
        assert!(rejected.is::<AtCapacity>());
        assert_eq!(s.open_connections(), 1);
    }

    #[tokio::test]
    async fn cloned_connection_holds_capacity_until_drain() {
        let (c, s) = endpoints();
        let s = s.with_connection_limit(1.try_into().unwrap());
        let addr = s.local_addr().unwrap();
        timeout(Duration::from_secs(10), async {
            let (a, b) = tokio::try_join!(c.connect(addr, "localhost"), s.accept()).unwrap();
            let held = b.clone();
            drop(b);
            let (rejected, err) = tokio::join!(c.connect(addr, "localhost"), s.accept());
            assert!(rejected.is_err());
            assert!(err.unwrap_err().is::<AtCapacity>());
            let mut tx = Sender::new(a);
            tx.send(2, Mode::Latest, b"still connected").unwrap();
            assert!(held.read_datagram().await.is_ok());
            held.close(0u32.into(), b"done");
            drop(held);
            drop(tx);
            while s.open_connections() != 0 {
                tokio::time::sleep(Duration::from_millis(10)).await
            }
            tokio::try_join!(c.connect(addr, "localhost"), s.accept()).unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn idle_deadlines_preserve_listener() {
        let (c, s) = endpoints();
        assert!(s.accept_until(Instant::now()).await.is_err());
        assert!(
            s.accept_until(Instant::now() + Duration::from_millis(15))
                .await
                .is_err()
        );
        assert_eq!(s.open_connections(), 0);
        let deadline = Instant::now() + Duration::from_secs(5);
        tokio::try_join!(
            c.connect(s.local_addr().unwrap(), "localhost"),
            s.accept_until(deadline)
        )
        .unwrap();
    }
}

mod ingress {
    use super::*;
    use std::time::{Duration, Instant};
    use velark::{
        profile::{Map, Profile},
        session::Ingress,
        wire::Header,
    };

    #[test]
    fn zero_and_malformed_traffic_cost_packets() {
        let t = Instant::now();
        assert!(Ingress::new(0, 2, 100, 8, t).is_none());
        assert!(Ingress::new(10, 2, 100, 0, t).is_none());
        let mut l = Ingress::new(10, 2, 1000, 8, t).unwrap();
        assert!(l.admit(0, t));
        assert!(!l.admit(9, t));
        assert!(!l.admit(0, t + Duration::from_millis(99)));
        assert!(l.admit(1, t + Duration::from_millis(100)));
        assert_eq!(l.dropped(), 2);
    }
    #[test]
    fn byte_budget_is_independent() {
        let t = Instant::now();
        let mut l = Ingress::new(100, 20, 100, 16, t).unwrap();
        assert!(l.admit(16, t));
        assert!(!l.admit(1, t));
        assert!(!l.admit(1, t + Duration::from_millis(9)));
        assert!(l.admit(1, t + Duration::from_millis(10)));
        assert!(!l.admit(usize::MAX, t));
    }
    #[tokio::test]
    async fn declined_packets_do_not_change_history() {
        let (_c, _s, a, b) = pair().await;
        let (_, rx) = split(b);
        let mut map = Map::default();
        map.set(1, Some(Profile::GAME_STATE));
        let mut rx = rx.guarded(
            map,
            Ingress::new(100, 10, 1000, 12, Instant::now()).unwrap(),
        );
        tokio::time::timeout(Duration::from_secs(4), async {
            let mut raw = Vec::new();
            let mut h = Header {
                mode: Mode::Latest,
                channel: 1,
                sequence: 900,
            };
            h.write(&[0; 7], &mut raw).unwrap();
            a.send_datagram(raw.clone().into()).unwrap();
            assert!(rx.recv().await.unwrap().is_none());
            h.sequence = 1;
            h.write(&[], &mut raw).unwrap();
            a.send_datagram(raw.clone().into()).unwrap();
            assert!(matches!(rx.recv().await.unwrap(), Some(Event::Data(_))));
            rx.set_channel(1, None);
            a.send_datagram(raw.into()).unwrap();
            assert!(matches!(rx.recv().await.unwrap(), Some(Event::Forbidden)));
            assert_eq!(rx.rate_drops(), 1);
            let d = rx.delivery();
            assert_eq!((d.accepted, d.forbidden, d.stale), (1, 1, 0));
        })
        .await
        .unwrap()
    }
    #[tokio::test]
    async fn malformed_packet_consumes_budget() {
        let (_c, _s, a, b) = pair().await;
        let (_, rx) = split(b);
        let mut rx = rx.guarded(
            Map::default(),
            Ingress::new(1, 1, 1024, 128, Instant::now()).unwrap(),
        );
        tokio::time::timeout(Duration::from_millis(900), async {
            a.send_datagram(vec![0].into()).unwrap();
            assert!(matches!(
                rx.recv().await.unwrap(),
                Some(Event::Malformed(_))
            ));
            a.send_datagram(vec![1].into()).unwrap();
            assert!(rx.recv().await.unwrap().is_none());
            assert_eq!((rx.rate_drops(), rx.delivery().malformed), (1, 1));
        })
        .await
        .unwrap();
    }
}
