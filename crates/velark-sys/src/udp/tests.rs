use super::*;
use std::{net::UdpSocket, time::Duration};

fn pair(at: &str) -> Option<(UdpSocket, UdpSocket)> {
    let (a, b) = (UdpSocket::bind(at).ok()?, UdpSocket::bind(at).ok()?);
    b.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    Some((a, b))
}
/// The next `n` datagrams, however the system bundled them.
fn take(batch: &Batch, socket: &UdpSocket, n: usize) -> Vec<(SocketAddr, Vec<u8>)> {
    const EACH: usize = 1 << 16;
    let mut all = vec![];
    let mut buffer = vec![0; 4 * EACH];
    while all.len() < n {
        if !batch.receives() {
            let (len, from) = socket.recv_from(&mut buffer).unwrap();
            all.push((from, buffer[..len].to_vec()));
            continue;
        }
        let mut got = [Received::default(); 4];
        let count = batch.receive(socket, &mut buffer, EACH, &mut got).unwrap();
        for (g, part) in got[..count].iter().zip(buffer.chunks(EACH)) {
            for one in part[..g.len].chunks(g.stride.max(1)) {
                all.push((g.from, one.to_vec()));
            }
        }
    }
    all
}

#[test]
fn many_datagrams_keep_their_bounds_and_sender() {
    for at in ["127.0.0.1:0", "[::1]:0"] {
        // Some machines have no IPv6.
        let Some((a, b)) = pair(at) else { continue };
        let (out, into) = (Batch::new(&a), Batch::new(&b));
        let (from, to) = (a.local_addr().unwrap(), b.local_addr().unwrap());
        for (size, len) in [(1200usize, 1200), (1200, 7 * 1200), (1000, 7500), (1, 5)] {
            let data: Vec<u8> = (0..len).map(|i| (i / size * 7 + i) as u8).collect();
            let size = if len.div_ceil(size) > out.segments() {
                len
            } else {
                size
            };
            out.send(&a, &data, size, to).unwrap_or_else(|e| {
                // Without segments this is one datagram, which only fits if it is small.
                assert!(
                    !out.receives() && out.segments() == 1,
                    "{at} {size} {len}: {e}"
                );
                a.send_to(&data, to).unwrap();
            });
            let expected: Vec<_> = data.chunks(size).map(|d| (from, d.to_vec())).collect();
            assert_eq!(
                take(&into, &b, expected.len()),
                expected,
                "{at} {size} {len}"
            );
        }
    }
}

#[test]
#[cfg(any(target_os = "linux", target_os = "android"))]
fn single_datagrams_of_many_lengths_are_told_apart() {
    let (a, b) = pair("127.0.0.1:0").unwrap();
    let into = Batch::new(&b);
    let sent: Vec<Vec<u8>> = (0..40u8).map(|i| vec![i; 1 + usize::from(i) * 9]).collect();
    for d in &sent {
        a.send_to(d, b.local_addr().unwrap()).unwrap();
    }
    let mut got: Vec<_> = take(&into, &b, 40).into_iter().map(|(_, d)| d).collect();
    got.sort();
    assert_eq!(got, sent);
}

#[test]
fn options_are_accepted() {
    let (a, _) = pair("127.0.0.1:0").unwrap();
    set_receive_buffer(&a, 1 << 18).unwrap();
    let known = cfg!(any(
        target_os = "linux",
        target_os = "android",
        windows,
        target_vendor = "apple"
    ));
    assert_eq!(Batch::new(&a).whole(), known);
    if let Some((a, _)) = pair("[::1]:0") {
        set_receive_buffer(&a, usize::MAX).ok();
        assert_eq!(Batch::new(&a).whole(), known);
    }
}

#[test]
fn an_empty_socket_does_not_block_and_nonsense_is_refused() {
    let (a, b) = pair("127.0.0.1:0").unwrap();
    b.set_nonblocking(true).unwrap();
    let batch = Batch::new(&b);
    let mut got = [Received::default(); 2];
    let mut buffer = [0; 4000];
    if batch.receives() {
        let none = batch.receive(&b, &mut buffer, 2000, &mut got).unwrap_err();
        assert_eq!(none.kind(), io::ErrorKind::WouldBlock);
    }
    let kind = |r: io::Result<usize>| r.unwrap_err().kind();
    let bad = io::ErrorKind::InvalidInput;
    assert_eq!(kind(batch.receive(&b, &mut buffer, 0, &mut got)), bad);
    assert_eq!(kind(batch.receive(&b, &mut buffer, 4001, &mut got)), bad);
    assert_eq!(kind(batch.receive(&b, &mut buffer, 2000, &mut [])), bad);
    let to = b.local_addr().unwrap();
    assert_eq!(batch.send(&a, &[0; 9], 0, to).unwrap_err().kind(), bad);
    assert_eq!(batch.send(&a, &[0; 9999], 1, to).unwrap_err().kind(), bad);
}

#[test]
#[cfg(any(target_os = "linux", target_os = "android", windows))]
fn addresses_survive() {
    for text in [
        "1.2.3.4:5",
        "255.0.0.1:65535",
        "[fe80::1:2%7]:9",
        "[::ffff:1.2.3.4]:80",
    ] {
        let address: SocketAddr = text.parse().unwrap();
        assert_eq!(Address::new(address).0.read(), Some(address));
    }
    assert_eq!(Address::default().read(), None);
}

#[test]
#[cfg(any(target_os = "linux", target_os = "android"))]
fn a_blocking_socket_waits_for_one_message_only() {
    let (a, b) = pair("127.0.0.1:0").unwrap();
    let batch = Batch::new(&b);
    a.send_to(b"one", b.local_addr().unwrap()).unwrap();
    let start = std::time::Instant::now();
    let mut got = [Received::default(); 4];
    let n = batch.receive(&b, &mut [0; 4000], 1000, &mut got).unwrap();
    assert_eq!((n, got[0].len), (1, 3));
    assert!(start.elapsed() < Duration::from_secs(4));
}

/// Also as one datagram that must not travel in fragments.
#[test]
fn a_socket_on_all_addresses_takes_both_families() {
    let Ok(both) = bind("[::]:0".parse().unwrap()) else {
        return;
    };
    let port = both.local_addr().unwrap().port();
    both.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let _batch = Batch::new(&both);
    for host in ["127.0.0.1", "::1"] {
        let host: std::net::IpAddr = host.parse().unwrap();
        // Some machines have no IPv6.
        let Ok(one) = bind((host, 0).into()) else {
            continue;
        };
        one.connect((host, port)).unwrap();
        one.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        one.send(b"ask").unwrap();
        let mut buffer = [0; 2000];
        let (n, from) = both.recv_from(&mut buffer).unwrap();
        assert_eq!(
            (&buffer[..n], from.ip().to_canonical()),
            (&b"ask"[..], host)
        );
        both.send_to(&[1; 1452], from).unwrap();
        assert_eq!(one.recv(&mut buffer).unwrap(), 1452, "{host}");
    }
}

#[test]
#[cfg(any(target_os = "linux", target_os = "android"))]
fn one_call_reaches_many_and_skips_what_fails() {
    for at in ["127.0.0.1:0", "[::1]:0"] {
        let Some((a, _)) = pair(at) else { continue };
        let out = Batch::new(&a);
        let all: Vec<_> = (0..5).map(|_| pair(at).unwrap().1).collect();
        let into: Vec<_> = all.iter().map(Batch::new).collect();
        let from = a.local_addr().unwrap();
        let (mut data, mut parts) = (vec![], vec![]);
        for (i, socket) in all.iter().enumerate() {
            // The third gets more than any datagram can hold, and nobody may miss out for that.
            let len = if i == 2 { 70_000 } else { 100 + i };
            data.resize(data.len() + len, i as u8);
            let to = socket.local_addr().unwrap();
            parts.push(Part { to, len, size: len });
        }
        if out.segments() > 1 {
            // Several for the last one.
            data.resize(data.len() + 250, 9);
            let to = parts[4].to;
            parts.push(Part {
                to,
                len: 250,
                size: 100,
            });
        }
        let (mut bytes, mut left) = (&data[..], &parts[..]);
        while !left.is_empty() {
            let n = out.send_all(&a, bytes, left).unwrap();
            bytes = &bytes[left[..n].iter().map(|p| p.len).sum::<usize>()..];
            left = &left[n..];
        }
        for i in [0, 1, 3, 4] {
            let mut expected = vec![(from, vec![i as u8; 100 + i])];
            if i == 4 && out.segments() > 1 {
                expected.extend([100, 100, 50].map(|n| (from, vec![9; n])));
            }
            assert_eq!(
                take(&into[i], &all[i], expected.len()),
                expected,
                "{at} {i}"
            );
        }
        assert!(out.send_all(&a, &data, &[]).is_err());
        assert!(out.send_all(&a, &data[..10], &parts).is_err());
    }
}
