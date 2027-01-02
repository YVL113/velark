//! Two clients meet directly, or find that they cannot. Start a server that both reach, then
//! two clients anywhere with the key that it prints:
//!
//! ```sh
//! meet server 0.0.0.0:7000
//! meet client <address of the server>:7000 <key> [seconds to go on for]
//! ```
//!
//! Anybody with the key gets in, so stop the server after the test.
use std::{
    error::Error,
    net::SocketAddr,
    time::{Duration, Instant},
};
use velark_kit::{
    Event, Identity, Introduction, Limits, Node, PublicKey, key_from_text, key_to_text,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const WAIT: Duration = Duration::from_secs(10);
/// Without an answer for this long, look for another way.
const SLOW: Duration = Duration::from_millis(500);
/// A call to the server: introduce us once more.
const AGAIN: u16 = 2;

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["server", addr] => server(addr.parse()?).await,
        ["client", addr, key, ref rest @ ..] => {
            let key = key_from_text(key).ok_or("bad key")?;
            let secs = rest.first().map_or(Ok(0), |s| s.parse())?;
            client(addr.parse()?, key, Duration::from_secs(secs)).await
        }
        _ => Err("meet server <ip:port> | meet client <ip:port> <key> [seconds]".into()),
    }
}

/// Introduces every two that come one after the other, again if they ask, and answers calls.
async fn server(addr: SocketAddr) -> Result<()> {
    let identity = Identity::generate()?;
    println!("key {}", key_to_text(&identity.public()));
    let mut node = Node::listen(addr, identity, [], Limits::anyone(16)).await?;
    let (mut waiting, mut pairs) = (None, vec![]);
    loop {
        match node.next().await? {
            Event::Connected { peer, .. } => match waiting.take() {
                None => waiting = Some(peer),
                Some(first) => {
                    if let Err(e) = node.introduce(first, peer).await {
                        // Such as when the first one has just left. Then this one waits.
                        println!("{e}");
                        waiting = Some(peer);
                    } else {
                        pairs.push((first, peer));
                    }
                }
            },
            Event::Disconnected { peer, .. } if waiting == Some(peer) => waiting = None,
            Event::Call(call) => {
                let with = |p: &&(_, _)| p.0 == call.peer() || p.1 == call.peer();
                if call.method() == AGAIN
                    && let Some(&(first, second)) = pairs.iter().find(with)
                    && let Err(e) = node.introduce(first, second).await
                {
                    println!("{e}");
                }
                let body = call.body().to_vec();
                let _ = call.answer(&body).await;
            }
            _ => {}
        }
    }
}

async fn introduced(node: &mut Node) -> Result<Introduction> {
    loop {
        if let Event::Introduced(introduction) = node.next().await? {
            return Ok(introduction);
        }
    }
}

async fn client(addr: SocketAddr, key: PublicKey, more: Duration) -> Result<()> {
    let mut node = Node::connect(addr, key, Identity::generate()?, Limits::default()).await?;
    println!("connected to the server, waiting for another client");
    let introduction = introduced(&mut node).await?;
    let hosts = introduction.hosts();
    let start = Instant::now();
    match node.meet(introduction, Limits::default()).await {
        Ok(direct) => {
            println!("found a way in {} ms", start.elapsed().as_millis());
            if more.is_zero() {
                // From here on nothing can go through the server.
                node.close().await;
                talk(direct, hosts).await?;
            } else {
                talk_on(direct, hosts, more, node).await?;
            }
            println!("DIRECT");
        }
        Err(e) => {
            println!("{e}");
            node.call(1, b"still there?", WAIT).await?;
            println!("SERVER");
            node.close().await;
        }
    }
    Ok(())
}

/// The guest calls ten times and leaves, the host answers.
async fn talk(mut node: Node, hosts: bool) -> Result<()> {
    if hosts {
        let mut answered = 0;
        loop {
            match tokio::time::timeout(WAIT, node.next()).await?? {
                Event::Call(call) => {
                    let body = call.body().to_vec();
                    call.answer(&body).await?;
                    answered += 1;
                }
                Event::Disconnected { .. } if answered >= 10 => return Ok(()),
                Event::Disconnected { reason, .. } => return Err(format!("{reason:?}").into()),
                _ => {}
            }
        }
    }
    let mut fastest = Duration::MAX;
    for _ in 0..10 {
        let start = Instant::now();
        if node.call(1, b"are you there?", WAIT).await? != b"are you there?" {
            return Err("a wrong answer".into());
        }
        fastest = fastest.min(start.elapsed());
    }
    println!("fastest answer {} us", fastest.as_micros());
    node.close().await;
    Ok(())
}

/// The guest calls for a while, and the host answers. Both look for another way through the
/// server once an answer takes too long.
async fn talk_on(mut direct: Node, hosts: bool, more: Duration, mut server: Node) -> Result<()> {
    if hosts {
        loop {
            tokio::select! {
                event = tokio::time::timeout(WAIT, direct.next()) => match event?? {
                    Event::Call(call) => {
                        let body = call.body().to_vec();
                        call.answer(&body).await?;
                    }
                    Event::Disconnected { reason, .. } => {
                        println!("{reason:?}");
                        return Ok(());
                    }
                    _ => {}
                },
                introduction = introduced(&mut server) => {
                    let moving = server.meet_again(introduction?, &direct);
                    tokio::spawn(async {
                        match moving.await {
                            Ok(()) => println!("found another way"),
                            Err(e) => println!("{e}"),
                        }
                    });
                }
            }
        }
    }
    let (begin, mut slowest) = (Instant::now(), Duration::ZERO);
    println!("calling");
    while begin.elapsed() < more {
        let start = Instant::now();
        let mut call = std::pin::pin!(direct.call(1, b"still there?", WAIT));
        match tokio::time::timeout(SLOW, &mut call).await {
            Ok(answer) => drop(answer?),
            Err(_) => {
                server.call(AGAIN, b"", WAIT).await?;
                let introduction = introduced(&mut server).await?;
                server.meet_again(introduction, &direct).await?;
                println!(
                    "found another way {} ms after the call",
                    start.elapsed().as_millis()
                );
                // The same call, which has been on its way all the time.
                call.await?;
            }
        }
        slowest = slowest.max(start.elapsed());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    println!("slowest answer {} ms", slowest.as_millis());
    direct.close().await;
    Ok(())
}
