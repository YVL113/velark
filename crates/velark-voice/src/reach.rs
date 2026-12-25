//! Which addresses this computer has, and how to get to a room that may have several.
use crate::chat::Failure;
use std::{
    net::{IpAddr, SocketAddr, UdpSocket},
    time::{Duration, Instant},
};
use tokio::{task::JoinSet, time::sleep};
use velark_kit::{Identity, Limits, Node, PublicKey};

/// The most addresses of its own that a room hands out, which leaves one for the internet.
pub const MOST_OWN: usize = 3;
/// How much earlier each address is tried than the one after it.
const HEAD_START: Duration = Duration::from_millis(250);
/// How long to wait to be let in.
const LET_IN: Duration = Duration::from_secs(15 * 60);

/// The addresses under which others may reach this computer, the likeliest first. Sends
/// nothing: it only asks the system which way packets to some places would leave.
pub fn own_addresses(v6: bool) -> Vec<IpAddr> {
    // The first is for documentation and shows the usual way out. That leads into a VPN if
    // one is on, so ask for the ways into the usual home networks too.
    let places: &[&str] = if v6 {
        &["[2001:db8::1]:9", "[fd00::1]:9"]
    } else {
        &[
            "192.0.2.1:9",
            "192.168.0.1:9",
            "192.168.1.1:9",
            "10.0.0.1:9",
            "172.16.0.1:9",
            // Still there on a network without a router.
            "224.0.0.251:9",
        ]
    };
    let local = if v6 { "[::]:0" } else { "0.0.0.0:0" };
    distinct(places.iter().filter_map(|place| {
        let socket = UdpSocket::bind(local).ok()?;
        socket.connect(place).ok()?;
        Some(socket.local_addr().ok()?.ip())
    }))
}

/// Each usable address once, at most `MOST_OWN`.
fn distinct(found: impl Iterator<Item = IpAddr>) -> Vec<IpAddr> {
    let mut all = Vec::new();
    for ip in found {
        if all.len() < MOST_OWN && !ip.is_unspecified() && !ip.is_loopback() && !all.contains(&ip) {
            all.push(ip);
        }
    }
    all
}

/// The session with whichever address answers first with the right key. The others are
/// tried side by side, each a little after the one before, and then given up. `door` is tried
/// again and again, since somebody has to open it first.
pub async fn connect(
    addrs: &[SocketAddr],
    door: Option<SocketAddr>,
    key: PublicKey,
) -> Result<Node, Failure> {
    let mut tries = JoinSet::new();
    if let Some(door) = door {
        tries.spawn(async move {
            let started = Instant::now();
            loop {
                let identity = Identity::generate().map_err(std::io::Error::other)?;
                match Node::connect(door, key, identity, Limits::default()).await {
                    Err(_) if started.elapsed() < LET_IN => {}
                    done => return done,
                }
                // An answer can also be a refusal, which comes at once.
                sleep(HEAD_START).await;
            }
        });
    }
    for (n, &addr) in addrs.iter().enumerate() {
        let identity = Identity::generate()?;
        tries.spawn(async move {
            sleep(HEAD_START * n as u32).await;
            Node::connect(addr, key, identity, Limits::default()).await
        });
    }
    let mut why = None;
    while let Some(done) = tries.join_next().await {
        match done {
            // Dropping the set ends the other tries.
            Ok(Ok(node)) => return Ok(node),
            Ok(Err(e)) => why = Some(e.to_string()),
            Err(e) => why = Some(e.to_string()),
        }
    }
    if door.is_some() {
        return Err("nobody let you in. Ask for a new invite".into());
    }
    let tried: Vec<_> = addrs.iter().map(SocketAddr::to_string).collect();
    Err(format!(
        "no answer from the room at {} ({}).\nIs it still open? Are you in the same network \
         as it, or did its host start it with --internet? Its firewall may be in the way.",
        tried.join(" or "),
        why.unwrap_or_else(|| "no address".into()),
    )
    .into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::listen;

    async fn room() -> (Node, PublicKey) {
        let identity = Identity::generate().unwrap();
        let key = identity.public();
        let node = listen("127.0.0.1:0".parse().unwrap(), identity)
            .await
            .unwrap();
        (node, key)
    }

    #[tokio::test]
    async fn the_address_that_answers_with_the_right_key_wins() {
        let (node, key) = room().await;
        let (other, _) = room().await;
        // Takes what comes and never answers.
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addrs = [
            silent.local_addr().unwrap(),
            other.local_addr(),
            node.local_addr(),
        ];
        let started = Instant::now();
        connect(&addrs, None, key).await.unwrap();
        // Well before the tries at the other two have run out.
        assert!(started.elapsed() < Duration::from_secs(3), "{started:?}");
    }

    #[tokio::test]
    async fn no_right_answer_says_where_it_looked() {
        let (other, _) = room().await;
        let addr = other.local_addr();
        let wrong = Identity::generate().unwrap().public();
        let error = connect(&[addr], None, wrong)
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains(&addr.to_string()), "{error}");
        assert!(connect(&[], None, wrong).await.is_err());
    }

    #[test]
    fn own_addresses_are_listed_once() {
        let ips = [
            "0.0.0.0",
            "192.168.1.2",
            "127.0.0.1",
            "192.168.1.2",
            "10.0.0.2",
            "10.0.0.3",
            "10.0.0.4",
        ];
        let kept = distinct(ips.iter().map(|ip| ip.parse().unwrap()));
        let kept: Vec<_> = kept.iter().map(IpAddr::to_string).collect();
        assert_eq!(kept, ["192.168.1.2", "10.0.0.2", "10.0.0.3"]);
    }
}
