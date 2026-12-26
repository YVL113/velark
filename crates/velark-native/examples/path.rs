//! Bulk data and small messages between two hosts, with figures every second. Made for
//! `tests/paths.sh`, which puts the two ends into networks of their own.
//!
//! `path server ADDRESS` prints its key and takes any client.
//! `path client ADDRESS KEY SECONDS` sends as much as goes through on a reliable channel, and a
//! message of 200 bytes every 20 ms on an unordered one, which the server sends back.
//! `path tcp-server ADDRESS` and `path tcp-client ADDRESS SECONDS` do the bulk part with the
//! TCP of the system, for comparison.
use std::{
    io::{Read, Write},
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream},
    time::{Duration, Instant},
};
use tokio::time::{MissedTickBehavior, interval, timeout_at};
use velark_native::{ChannelConfig, Config, Event, Identity, net::AsyncSocket};

type Error = Box<dyn std::error::Error + Send + Sync>;
const PING: u8 = 1;
const BULK: u8 = 2;
const SECOND: Duration = Duration::from_secs(1);

fn channels() -> Vec<ChannelConfig> {
    vec![
        ChannelConfig::unordered(PING).priority(1),
        ChannelConfig::reliable(BULK)
            .priority(9)
            .window(2048)
            .queue_bytes(4 << 20),
    ]
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Error> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["server", at] => server(at.parse()?).await,
        ["client", to, key, secs] => client(to.parse()?, parse(key)?, secs.parse()?).await,
        ["tcp-server", at] => tcp_server(at.parse()?),
        ["tcp-client", to, secs] => tcp_client(to.parse()?, secs.parse()?),
        _ => Err("path server|client|tcp-server|tcp-client, see the source".into()),
    }
}
fn parse(key: &str) -> Result<[u8; 32], Error> {
    let bytes: Result<Vec<u8>, _> = (0..key.len() / 2)
        .map(|i| u8::from_str_radix(key.get(2 * i..2 * i + 2).unwrap_or("?"), 16))
        .collect();
    bytes?.try_into().map_err(|_| "a key has 64 digits".into())
}

async fn server(at: SocketAddr) -> Result<(), Error> {
    let me = Identity::generate()?;
    let key: String = me.public().iter().map(|b| format!("{b:02x}")).collect();
    let mut config = Config::new(me, channels());
    config.max_strangers = 8;
    config.max_strangers_per_host = 8;
    let mut socket = AsyncSocket::listen(at, config).await?;
    println!("key {key}");
    // The bulk bytes so far travel back with each small message.
    let mut bytes = std::collections::HashMap::new();
    let mut replies = Vec::new();
    loop {
        let on_event = |e: Event<'_>| match e {
            Event::Message {
                conn,
                channel,
                payload,
            } => {
                let sum = bytes.entry(conn).or_insert(0u64);
                if channel == BULK {
                    *sum += payload.len() as u64;
                } else {
                    let mut reply = payload.to_vec();
                    reply[8..16].copy_from_slice(&sum.to_be_bytes());
                    replies.push((conn, reply));
                }
            }
            Event::Closed { conn, .. } => {
                bytes.remove(&conn);
            }
            Event::Connected { .. } => {}
        };
        socket.recv(on_event).await?;
        for (conn, reply) in replies.drain(..) {
            // The session may have ended meanwhile.
            let _ = socket.send(conn, PING, &reply).await;
        }
    }
}

async fn client(to: SocketAddr, key: [u8; 32], secs: u32) -> Result<(), Error> {
    let any: SocketAddr = match to {
        SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    let config = Config::new(Identity::generate()?, channels());
    let (mut socket, id) = AsyncSocket::connect(any, to, key, config).await?;
    println!("second mbit_s datagram rtt_ms sent lost pings answered p50_ms worst_ms");
    let start = Instant::now();
    let mut tick = interval(Duration::from_millis(20));
    tick.set_missed_tick_behavior(MissedTickBehavior::Burst);
    let (mut before, mut sent_before, mut lost_before) = (0, 0, 0);
    let mut delivered = 0;
    for second in 1..=secs {
        let end = tokio::time::Instant::from_std(start + SECOND * second);
        let (mut ages, mut pings) = (Vec::new(), 0);
        while tokio::time::Instant::now() < end {
            // Keep the queue filled. A full one is no error here.
            while socket.send(id, BULK, &[7; 16 * 1024]).await.is_ok() {}
            let mut on_event = |e: Event<'_>| match e {
                Event::Message { payload, .. } => {
                    let number =
                        |i: usize| payload[i..i + 8].try_into().map_or(0, u64::from_be_bytes);
                    ages.push((start.elapsed().as_micros() as u64).saturating_sub(number(0)));
                    delivered = delivered.max(number(8));
                }
                Event::Closed { reason, .. } => {
                    println!("closed {reason:?}");
                    std::process::exit(1);
                }
                Event::Connected { .. } => {}
            };
            tokio::select! {
                due = timeout_at(end, tick.tick()) => if due.is_ok() {
                    let mut ping = [0; 200];
                    ping[..8].copy_from_slice(&(start.elapsed().as_micros() as u64).to_be_bytes());
                    pings += 1;
                    let _ = socket.send(id, PING, &ping).await;
                },
                r = socket.recv(&mut on_event) => r?,
            }
        }
        ages.sort_unstable();
        let ms = |i: usize| ages.get(i).map_or(-1.0, |&a| a as f64 / 1000.0);
        let stats = socket.endpoint().stats(id).ok_or("no session")?;
        println!(
            "{second} {:.1} {} {:.1} {} {} {pings} {} {:.1} {:.1}",
            (delivered - before) as f64 * 8e-6,
            stats.datagram_size,
            stats.smoothed_rtt.unwrap_or_default().as_secs_f64() * 1e3,
            stats.packets_sent - sent_before,
            stats.packets_lost - lost_before,
            ages.len(),
            ms(ages.len() / 2),
            ms(ages.len().saturating_sub(1)),
        );
        (before, sent_before, lost_before) = (delivered, stats.packets_sent, stats.packets_lost);
    }
    socket.close(id, 0).await?;
    Ok(())
}

/// Tells the client once a second how much came.
fn tcp_server(at: SocketAddr) -> Result<(), Error> {
    for stream in TcpListener::bind(at)?.incoming() {
        let mut stream = stream?;
        std::thread::spawn(move || {
            let mut buffer = vec![0; 1 << 17];
            let (mut sum, mut next) = (0u64, Instant::now() + SECOND);
            while let Ok(n @ 1..) = stream.read(&mut buffer) {
                sum += n as u64;
                if Instant::now() >= next {
                    next += SECOND;
                    if stream.write_all(&sum.to_be_bytes()).is_err() {
                        return;
                    }
                }
            }
        });
    }
    Ok(())
}
fn tcp_client(to: SocketAddr, secs: u64) -> Result<(), Error> {
    let mut stream = TcpStream::connect(to)?;
    let mut back = stream.try_clone()?;
    std::thread::spawn(move || {
        let (mut sum, mut before) = ([0; 8], 0);
        println!("second mbit_s");
        for second in 1u32.. {
            if back.read_exact(&mut sum).is_err() {
                return;
            }
            let now = u64::from_be_bytes(sum);
            println!("{second} {:.1}", (now - before) as f64 * 8e-6);
            before = now;
        }
    });
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(secs) {
        stream.write_all(&[7; 1 << 16])?;
    }
    Ok(())
}
