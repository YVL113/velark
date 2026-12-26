//! The client changes address and proves the new one.
use std::net::SocketAddr;
use std::time::Duration;

use super::client::{Client, Delivery};
use super::endpoint::{HOME, Server};

const NOW: Duration = Duration::ZERO;

fn away() -> SocketAddr {
    ([198, 51, 100, 2], 9000).into()
}

/// What the server sends at once, opened by the client.
fn sent(server: &mut Server, client: &mut Client) -> Vec<(SocketAddr, usize, Delivery)> {
    std::iter::from_fn(|| server.poll_to())
        .map(|(to, p)| (to, p.len(), client.receive(NOW, &p).unwrap()))
        .collect()
}

fn challenges(out: &[(SocketAddr, usize, Delivery)]) -> Vec<(SocketAddr, [u8; 8])> {
    out.iter()
        .filter_map(|(to, _, got)| Some((*to, got.challenge?)))
        .collect()
}

#[test]
fn a_moved_client_answers_the_challenge() {
    let (mut server, mut client) = Server::connect(false);
    let id = server.conn.unwrap();
    // A message of the server that the client has not acknowledged when it moves.
    server.send(3, b"unheard");
    // This packet is overtaken and arrives from the new address later.
    let old = client.seal(&[1]);
    server.feed(&client.seal(&[1]));
    sent(&mut server, &mut client);

    server.from = away();
    server.feed(&old);
    assert_eq!(challenges(&sent(&mut server, &mut client)), []);

    server.feed(&client.send(1, b"from afar"));
    assert_eq!(server.messages, [(1, b"from afar".to_vec())]);
    let out = sent(&mut server, &mut client);
    let [(to, token)] = challenges(&out)[..] else {
        panic!("no challenge")
    };
    assert_eq!(to, away());
    // Nothing else goes to an unproved address.
    assert!(out.iter().all(|(to, _, got)| *to == HOME || got.data == 0));
    assert_eq!(server.end.address(id), Some(HOME));

    // The smallest packet that can be, with a short number and one PING.
    let ping = client.seal(&[1]);
    assert_eq!(ping.len(), 24);
    server.feed(&ping);
    assert_eq!(challenges(&sent(&mut server, &mut client)), [(to, token)]);

    // The right token from another address proves nothing.
    server.from = ([203, 0, 113, 3], 1).into();
    server.feed(&client.path_response(token));
    assert_eq!(server.end.address(id), Some(HOME));
    server.from = away();
    let mut wrong = token;
    wrong[0] ^= 1;
    server.feed(&client.path_response(wrong));
    assert_eq!(server.end.address(id), Some(HOME));
    // Only one unproved address is kept. The packet from elsewhere displaced this one,
    // which therefore got a new token on its return.
    let out = sent(&mut server, &mut client);
    let &(_, new) = challenges(&out).last().unwrap();
    assert_ne!(new, token);
    server.feed(&client.path_response(token));
    assert_eq!(server.end.address(id), Some(HOME));
    let token = new;

    server.feed(&client.path_response(token));
    assert_eq!(server.end.address(id), Some(away()));
    assert_eq!(server.end.stats(id).unwrap().migrations, 1);
    // The segment is repeated at once, to the new address.
    let out = sent(&mut server, &mut client);
    assert!(out.iter().all(|(to, ..)| *to == away()));
    let messages: Vec<_> = out.into_iter().flat_map(|(.., got)| got.messages).collect();
    assert_eq!(messages, [(3, b"unheard".to_vec())]);
    assert!(server.closed.is_none());
}
