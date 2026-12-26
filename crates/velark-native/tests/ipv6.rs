//! Sessions over IPv6, and a server that takes both families.
use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    time::Duration,
};
use tokio::{task::JoinHandle, time::timeout};
use velark_native::{
    ChannelConfig, CloseReason, Config, ConnId, Event, Identity, net::AsyncSocket,
};

const V6: SocketAddr = SocketAddr::new(std::net::IpAddr::V6(Ipv6Addr::LOCALHOST), 0);
const V4: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 0);

/// Some machines have no IPv6.
fn missing() -> bool {
    let missing = UdpSocket::bind(V6).is_err();
    if missing {
        eprintln!("skipped, there is no IPv6 here");
    }
    missing
}
fn channels() -> Vec<ChannelConfig> {
    vec![
        ChannelConfig::latest(1),
        ChannelConfig::reliable(2).queue_bytes(1 << 20),
        ChannelConfig::unordered(3),
    ]
}
/// Answers with the length of each message and its first byte, until `clients` have left.
async fn serve(
    at: SocketAddr,
    clients: usize,
    ask: bool,
) -> (SocketAddr, [u8; 32], Vec<Identity>, JoinHandle<Vec<u64>>) {
    let me = Identity::generate().unwrap();
    let key = me.public();
    let ids: Vec<_> = (0..clients)
        .map(|_| Identity::generate().unwrap())
        .collect();
    let mut config = ids
        .iter()
        .fold(Config::new(me, channels()), |c, id| c.allow(id.public()));
    if ask {
        config.quick_handshakes_per_second = 0;
    }
    let mut socket = AsyncSocket::listen(at, config).await.unwrap();
    let addr = socket.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut left, mut migrations) = (clients, vec![]);
        while left > 0 {
            let mut replies: Vec<(ConnId, u8, Vec<u8>)> = vec![];
            let on_event = |e: Event<'_>| match e {
                Event::Message {
                    conn,
                    channel,
                    payload,
                } => {
                    let mut reply = (payload.len() as u32).to_be_bytes().to_vec();
                    reply.extend(payload.first());
                    replies.push((conn, channel, reply));
                }
                Event::Closed { reason, .. } => {
                    assert_eq!(reason, CloseReason::Peer(3));
                    left -= 1;
                }
                Event::Connected { .. } => {}
            };
            socket.recv(on_event).await.unwrap();
            for (conn, channel, reply) in replies {
                socket.send(conn, channel, &reply).await.unwrap();
                migrations.push(socket.endpoint().stats(conn).unwrap().migrations);
            }
        }
        migrations
    });
    (addr, key, ids, server)
}
async fn ask(client: &mut AsyncSocket, id: ConnId, channel: u8, data: &[u8]) {
    client.send(id, channel, data).await.unwrap();
    let mut back = None;
    let answered = async {
        while back.is_none() {
            let on_event = |e: Event<'_>| match e {
                Event::Message { payload, .. } => back = Some(payload.to_vec()),
                e => panic!("{e:?}"),
            };
            client.recv(on_event).await.unwrap();
        }
    };
    timeout(Duration::from_secs(10), answered).await.unwrap();
    let mut wanted = (data.len() as u32).to_be_bytes().to_vec();
    wanted.extend(data.first());
    assert_eq!(back, Some(wanted));
}

/// Every kind of channel, at once and with a cookie in between, before and after a move.
#[tokio::test]
async fn sessions_work_and_move_over_ipv6() {
    if missing() {
        return;
    }
    for with_cookie in [false, true] {
        let (to, key, mut ids, server) = serve(V6, 1, with_cookie).await;
        let config = Config::new(ids.remove(0), channels());
        let (mut client, id) = AsyncSocket::connect(V6, to, key, config).await.unwrap();
        for round in 0..2u8 {
            for (channel, len) in [(1, 1), (1, 9000), (2, 60_000), (3, 5000), (3, 1)] {
                ask(&mut client, id, channel, &vec![round; len]).await;
            }
            client.rebind(V6).await.unwrap();
        }
        client.close(id, 3).await.unwrap();
        let moved = server.await.unwrap();
        assert_eq!((moved.first(), moved.last()), (Some(&0), Some(&1)));
    }
}

/// 1452 bytes and the headers of UDP and IPv6 are 1500, what Ethernet carries.
#[tokio::test]
async fn bulk_grows_its_datagrams_over_ipv6() {
    if missing() {
        return;
    }
    let (to, key, mut ids, server) = serve(V6, 1, false).await;
    let config = Config::new(ids.remove(0), channels());
    let (mut client, id) = AsyncSocket::connect(V6, to, key, config).await.unwrap();
    for n in 0..60u8 {
        ask(&mut client, id, 2, &vec![n; 60_000]).await;
    }
    let before = client.endpoint().stats(id).unwrap();
    for n in 0..20u8 {
        ask(&mut client, id, 2, &vec![n; 60_000]).await;
    }
    let after = client.endpoint().stats(id).unwrap();
    let sent = |s: &velark_native::Stats| s.packets_sent - s.packets_lost;
    let each = 20 * 60_000 / (sent(&after) - sent(&before));
    assert!((1201..=1452).contains(&each), "{each}");
    client.close(id, 3).await.unwrap();
    server.await.unwrap();
}

/// A server on `[::]` is reached over either family.
#[tokio::test]
async fn one_server_takes_both_families() {
    if missing() {
        return;
    }
    let (at, key, mut ids, server) = serve((Ipv6Addr::UNSPECIFIED, 0).into(), 2, true).await;
    for local in [V4, V6] {
        let config = Config::new(ids.remove(0), channels());
        let to = (local.ip(), at.port()).into();
        let dial = AsyncSocket::connect(local, to, key, config);
        let (mut client, id) = dial.await.unwrap_or_else(|e| panic!("{local}: {e}"));
        ask(&mut client, id, 2, &[7; 40_000]).await;
        client.rebind(local).await.unwrap();
        ask(&mut client, id, 1, &[8; 40]).await;
        client.close(id, 3).await.unwrap();
    }
    server.await.unwrap();
}
