//! A message inside INIT, and resume tokens that replace the cookie.
use std::time::Duration;

use velark_native::ChannelConfig;

use super::client::{Client, Early, Resume};
use super::endpoint::Server;

const NOW: Duration = Duration::ZERO;

fn server(takes_early: bool) -> Server {
    let channels = vec![
        ChannelConfig::unordered(1).early(takes_early),
        ChannelConfig::reliable(3).window(64).early(takes_early),
    ];
    Server::listen(channels, false)
}

/// Dial until RESPONSE, and tell whether a cookie was asked for.
fn dial(
    server: &mut Server,
    nonce: u8,
    token: Option<&[u8; 36]>,
    message: Option<(u8, &[u8])>,
) -> (Client, Resume, bool, Vec<u8>) {
    server.conn = None;
    let key = Server::key();
    let proof = token.copied().unwrap_or([0; 36]);
    let mut attempt = Early::new(key, nonce, 40, &proof, token, message);
    let mut answer = server.feed(&attempt.init).expect("an answer");
    let asked = answer.len() == 49;
    if asked {
        assert!(server.messages.is_empty() && server.conn.is_none());
        let cookie = attempt.cookie(&answer).unwrap();
        attempt = Early::new(key, nonce, 41, &cookie, token, message);
        answer = server.feed(&attempt.init).expect("response");
    }
    assert_eq!(answer.len(), 94);
    // A lost RESPONSE: the same INIT gets the same one, and delivers nothing again.
    assert_eq!(server.feed(&attempt.init).unwrap(), answer);
    let init = attempt.init.to_vec();
    let (client, resume) = attempt.finish(&answer).expect("extended response");
    (client, resume, asked, init)
}

/// What the server's application got since the last look.
fn take(server: &mut Server) -> Vec<(u8, Vec<u8>)> {
    std::mem::take(&mut server.messages)
}

#[test]
fn early_message_then_a_token() {
    let mut server = server(true);
    let (mut client, first, asked, _) = dial(&mut server, 1, None, Some((3, b"early")));
    assert!(asked && first.taken);
    // Delivered before the client has confirmed the keys, and answered at once.
    assert_eq!(take(&mut server), [(3, b"early".to_vec())]);
    let answer = server.send(3, b"answer");
    let got = client.receive(NOW, &answer).unwrap();
    assert_eq!(got.messages, [(3, b"answer".to_vec())]);
    server.feed(&client.acknowledge(false));
    // The early message took no number: this one is number 0 of its channel.
    server.feed(&client.send(3, b"next"));
    assert_eq!(take(&mut server), [(3, b"next".to_vec())]);

    // With the token there is no cookie, and one round trip is enough.
    let message = Some((1, &b"again"[..]));
    let (mut client, second, asked, recorded) = dial(&mut server, 2, Some(&first.token), message);
    assert!(!asked && second.taken);
    assert_ne!(first.token, second.token);
    assert_eq!(take(&mut server), [(1, b"again".to_vec())]);
    server.feed(&client.seal(&[1]));
    // The recorded INIT delivers nothing more.
    server.conn = None;
    server.feed(&recorded);
    assert!(take(&mut server).is_empty());

    // A token works once. Used again it counts as a missing cookie.
    let message = Some((1, &b"slower"[..]));
    let (_, third, asked, _) = dial(&mut server, 3, Some(&first.token), message);
    assert!(asked && third.taken);
    assert_eq!(take(&mut server), [(1, b"slower".to_vec())]);

    // It is bound to the address, not the port. A token needs no message.
    server.from.set_port(1);
    let (_, fourth, asked, _) = dial(&mut server, 4, Some(&third.token), None);
    assert!(!asked && !fourth.taken && take(&mut server).is_empty());
    server.from = ([203, 0, 113, 3], 1).into();
    assert!(dial(&mut server, 5, Some(&fourth.token), None).2);
}

#[test]
fn early_message_not_taken() {
    let mut server = server(false);
    let (mut client, resume, ..) = dial(&mut server, 1, None, Some((3, b"later")));
    assert!(!resume.taken);
    assert!(take(&mut server).is_empty());
    // It goes as an ordinary message, with number 0.
    server.feed(&client.send(3, b"later"));
    assert_eq!(take(&mut server), [(3, b"later".to_vec())]);
}
