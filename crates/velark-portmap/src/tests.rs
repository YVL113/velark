//! A fake PCP and NAT-PMP gateway and a fake UPnP router, all on 127.0.0.1.
use super::*;
use crate::{gateway, http, upnp};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, UdpSocket},
    time::{Instant, sleep, timeout},
};

const PUBLIC: Ipv4Addr = Ipv4Addr::new(93, 184, 7, 7);
const MOVED: Ipv4Addr = Ipv4Addr::new(93, 184, 7, 8);
const LOCAL: Ipv4Addr = Ipv4Addr::LOCALHOST;

fn v4(addr: SocketAddr) -> SocketAddrV4 {
    match addr {
        SocketAddr::V4(a) => a,
        SocketAddr::V6(_) => panic!("IPv6"),
    }
}

/// A network with nothing in it. Short waits, so that silence is quick.
async fn nowhere() -> (Net, UdpSocket) {
    // Held so that nobody else gets the port, and never read.
    let silent = UdpSocket::bind((LOCAL, 0)).await.unwrap();
    let addr = v4(silent.local_addr().unwrap());
    let net = Net {
        gateways: Some(vec![]),
        ssdp: addr,
        tries: vec![Duration::from_millis(60); 2],
        ssdp_wait: Duration::from_millis(150),
        http_wait: Duration::from_secs(4),
        renew: (Duration::ZERO, Duration::from_secs(3600)),
        loopback: true,
    };
    (net, silent)
}

fn wish() -> Wish {
    Wish {
        local_port: 7000,
        seconds: 600,
        permanent_ok: false,
    }
}

async fn open_in(net: &Net) -> Result<Mapping, Error> {
    open_on(net.clone(), wish(), 0).await
}

async fn event(mapping: &mut Mapping) -> Event {
    let next = timeout(Duration::from_secs(5), mapping.next_event()).await;
    next.expect("no event").expect("closed")
}

// ---- PCP and NAT-PMP ----

#[derive(Clone, Copy, PartialEq)]
enum Speaks {
    Pcp,
    NatPmp,
}

struct Gateway {
    speaks: Speaks,
    ip: Ipv4Addr,
    result: u8,
    /// Sent before every true reply, to be passed over.
    noise: bool,
    silent: bool,
    requests: Vec<Vec<u8>>,
    /// Acts on a request to map, but its reply never arrives.
    loses_map_replies: bool,
    /// How many requests to remove do not arrive.
    loses_removals: usize,
    /// Whether it holds a forward.
    holds: bool,
}
impl Gateway {
    /// What it does with a datagram, and what comes back.
    fn take(&mut self, q: &[u8]) -> Vec<Vec<u8>> {
        self.requests.push(q.to_vec());
        if self.silent {
            return vec![];
        }
        let lifetime = match (q, self.speaks) {
            ([2, ..], Speaks::Pcp) => &q[4..8],
            ([0, 1, ..], Speaks::NatPmp) => &q[8..12],
            _ => return self.reply(q),
        };
        if lifetime == [0; 4] {
            if self.loses_removals > 0 {
                self.loses_removals -= 1;
                return vec![];
            }
            self.holds = false;
        } else if self.result == 0 {
            self.holds = true;
            if self.loses_map_replies {
                return vec![];
            }
        }
        self.reply(q)
    }

    fn reply(&self, q: &[u8]) -> Vec<Vec<u8>> {
        match (q.first(), self.speaks) {
            (Some(2), Speaks::Pcp) => {
                let mut r = vec![2, 0x81, 0, self.result];
                r.extend(&q[4..8]);
                r.extend([0; 16]);
                r.extend(&q[24..42]);
                r.extend(40_000u16.to_be_bytes());
                r.extend(self.ip.to_ipv6_mapped().octets());
                let mut out = vec![];
                if self.noise {
                    let mut wrong_nonce = r.clone();
                    wrong_nonce[24] ^= 1;
                    wrong_nonce[44..60].copy_from_slice(&MOVED.to_ipv6_mapped().octets());
                    let mut wrong_port = r.clone();
                    wrong_port[41] ^= 1;
                    wrong_port[43] ^= 1;
                    out = vec![
                        wrong_nonce,
                        wrong_port,
                        r[..30].to_vec(),
                        vec![2],
                        vec![9; 1100],
                    ];
                }
                out.push(r);
                out
            }
            (Some(2), Speaks::NatPmp) => vec![vec![0, 0x81, 0, 1, 0, 0, 0, 0]],
            (Some(0), Speaks::NatPmp) if q[1] == 0 => {
                let mut r = vec![0, 0x80, 0, self.result, 0, 0, 0, 9];
                r.extend(self.ip.octets());
                vec![r]
            }
            (Some(0), Speaks::NatPmp) => {
                let mut r = vec![0, 0x81, 0, self.result, 0, 0, 0, 9];
                r.extend(&q[4..6]);
                r.extend(40_000u16.to_be_bytes());
                r.extend(&q[8..12]);
                let mut wrong = r.clone();
                wrong[9] ^= 1;
                wrong[11] ^= 1;
                if self.noise { vec![wrong, r] } else { vec![r] }
            }
            _ => vec![],
        }
    }
}

async fn gateway(speaks: Speaks) -> (Net, UdpSocket, Arc<Mutex<Gateway>>) {
    let (mut net, silent) = nowhere().await;
    let socket = UdpSocket::bind((LOCAL, 0)).await.unwrap();
    net.gateways = Some(vec![v4(socket.local_addr().unwrap())]);
    let state = Arc::new(Mutex::new(Gateway {
        speaks,
        ip: PUBLIC,
        result: 0,
        noise: false,
        silent: false,
        requests: vec![],
        loses_map_replies: false,
        loses_removals: 0,
        holds: false,
    }));
    let shared = state.clone();
    tokio::spawn(async move {
        let mut buf = [0; 1100];
        loop {
            let Ok((n, from)) = socket.recv_from(&mut buf).await else {
                continue;
            };
            let replies = shared.lock().unwrap().take(&buf[..n]);
            for r in replies {
                let _ = socket.send_to(&r, from).await;
            }
        }
    });
    (net, silent, state)
}

#[tokio::test]
async fn pcp_maps_and_removes_with_the_same_nonce() {
    let (net, _s, state) = gateway(Speaks::Pcp).await;
    let mapping = open_in(&net).await.unwrap();
    assert_eq!(mapping.protocol(), Protocol::Pcp);
    assert_eq!(mapping.external(), (PUBLIC, 40_000).into());
    mapping.close().await.unwrap();
    let requests = &state.lock().unwrap().requests;
    let [add, remove] = &requests[..] else {
        panic!("{requests:?}")
    };
    assert_eq!(add[4..8], 600u32.to_be_bytes());
    assert_eq!(remove[4..8], [0; 4]);
    assert_eq!(add[24..36], remove[24..36]);
    assert_eq!(add[40..42], 7000u16.to_be_bytes());
}

#[tokio::test]
async fn replies_that_do_not_match_the_request_are_passed_over() {
    for speaks in [Speaks::Pcp, Speaks::NatPmp] {
        let (net, _s, state) = gateway(speaks).await;
        state.lock().unwrap().noise = true;
        let mapping = open_in(&net).await.unwrap();
        assert_eq!(mapping.external(), (PUBLIC, 40_000).into());
    }
}

#[tokio::test]
async fn an_old_gateway_is_asked_by_nat_pmp() {
    let (net, _s, state) = gateway(Speaks::NatPmp).await;
    let mapping = open_in(&net).await.unwrap();
    assert_eq!(mapping.protocol(), Protocol::NatPmp);
    assert_eq!(mapping.external(), (PUBLIC, 40_000).into());
    mapping.close().await.unwrap();
    let last = state.lock().unwrap().requests.last().unwrap().clone();
    assert_eq!(last, [0, 1, 0, 0, 0x1b, 0x58, 0, 0, 0, 0, 0, 0]);
}

#[tokio::test]
async fn a_second_router_is_told_apart_and_nothing_is_left_open() {
    for speaks in [Speaks::Pcp, Speaks::NatPmp] {
        let (net, _s, state) = gateway(speaks).await;
        let inner = Ipv4Addr::new(100, 90, 1, 2);
        state.lock().unwrap().ip = inner;
        assert_eq!(open_in(&net).await.err(), Some(Error::NotPublic(inner)));
        let requests = &state.lock().unwrap().requests;
        // PCP made one and took it back. NAT-PMP asks the address first and makes none.
        let made: Vec<_> = requests
            .iter()
            .filter(|r| (r[0] == 2 && speaks == Speaks::Pcp) || (r[0] == 0 && r[1] == 1))
            .collect();
        match speaks {
            Speaks::Pcp => assert_eq!(made.last().unwrap()[4..8], [0; 4]),
            Speaks::NatPmp => assert!(made.is_empty(), "{made:?}"),
        }
    }
}

#[tokio::test]
async fn a_refusal_and_silence_are_told_apart() {
    let (net, _s, state) = gateway(Speaks::Pcp).await;
    state.lock().unwrap().result = 2;
    assert_eq!(open_in(&net).await.err(), Some(Error::Refused(2)));
    state.lock().unwrap().silent = true;
    let start = Instant::now();
    assert_eq!(open_in(&net).await.err(), Some(Error::NoRouter));
    assert!(start.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn it_renews_and_reports_a_new_address_and_a_lost_router() {
    let (mut net, _s, state) = gateway(Speaks::Pcp).await;
    net.renew.1 = Duration::from_millis(30);
    let mut mapping = open_in(&net).await.unwrap();
    state.lock().unwrap().ip = MOVED;
    let moved = (MOVED, 40_000).into();
    assert_eq!(event(&mut mapping).await, Event::Changed(moved));
    assert_eq!(mapping.external(), moved);
    state.lock().unwrap().silent = true;
    assert_eq!(event(&mut mapping).await, Event::Failed(Error::NoRouter));
    // A renewal without an answer never asks for removal.
    let removal = |r: &Vec<u8>| r[0] == 2 && r[4..8] == [0; 4];
    sleep(Duration::from_millis(300)).await;
    assert!(!state.lock().unwrap().requests.iter().any(removal));
    state.lock().unwrap().silent = false;
    assert_eq!(event(&mut mapping).await, Event::Recovered(moved));
    mapping.close().await.unwrap();
}

/// The last datagrams of a test may still be on their way.
async fn let_go(state: &Mutex<Gateway>) -> bool {
    for _ in 0..100 {
        if !state.lock().unwrap().holds {
            return true;
        }
        sleep(Duration::from_millis(10)).await;
    }
    false
}

#[tokio::test]
async fn a_forward_made_by_a_request_whose_reply_is_lost_is_removed() {
    for speaks in [Speaks::Pcp, Speaks::NatPmp] {
        let (net, _s, state) = gateway(speaks).await;
        state.lock().unwrap().loses_map_replies = true;
        assert_eq!(open_in(&net).await.err(), Some(Error::NoRouter));
        assert!(let_go(&state).await);
    }
}

#[tokio::test]
async fn a_nat_pmp_removal_that_is_lost_is_sent_again() {
    let (mut net, _s, state) = gateway(Speaks::NatPmp).await;
    net.tries = vec![Duration::from_millis(60); 3];
    {
        let mut g = state.lock().unwrap();
        g.loses_map_replies = true;
        g.loses_removals = 1;
    }
    assert_eq!(open_in(&net).await.err(), Some(Error::NoRouter));
    assert!(let_go(&state).await);
}

#[tokio::test]
async fn giving_up_while_the_router_is_asked_removes_the_forward() {
    for speaks in [Speaks::Pcp, Speaks::NatPmp] {
        let (mut net, _s, state) = gateway(speaks).await;
        net.tries = vec![Duration::from_secs(30); 2];
        state.lock().unwrap().loses_map_replies = true;
        // PCP asks first and is told no by a NAT-PMP gateway.
        let gave_up = timeout(Duration::from_millis(300), open_in(&net)).await;
        assert!(gave_up.is_err());
        assert!(let_go(&state).await);
    }
}

#[tokio::test]
async fn nothing_is_left_at_the_gateway_when_upnp_takes_over() {
    let (mut net, router) = router().await;
    let (with_gateway, _s, state) = gateway(Speaks::NatPmp).await;
    net.gateways = with_gateway.gateways;
    state.lock().unwrap().loses_map_replies = true;
    let mapping = open_in(&net).await.unwrap();
    assert_eq!(mapping.protocol(), Protocol::Upnp);
    assert!(!state.lock().unwrap().holds);
    assert!(!router.lock().unwrap().forwards.is_empty());
}

#[tokio::test]
async fn a_nat_pmp_renewal_without_an_answer_never_asks_for_removal() {
    let (mut net, _s, state) = gateway(Speaks::NatPmp).await;
    net.renew.1 = Duration::from_millis(30);
    let mut mapping = open_in(&net).await.unwrap();
    state.lock().unwrap().loses_map_replies = true;
    assert_eq!(event(&mut mapping).await, Event::Failed(Error::NoRouter));
    sleep(Duration::from_millis(300)).await;
    assert!(state.lock().unwrap().holds);
}

#[tokio::test]
async fn port_0_is_never_sent() {
    let (net, _s, state) = gateway(Speaks::NatPmp).await;
    let none = Wish {
        local_port: 0,
        ..wish()
    };
    assert_eq!(open_on(net, none, 1).await.err(), Some(Error::NoPort));
    assert!(state.lock().unwrap().requests.is_empty());
}

// ---- UPnP ----

#[derive(Clone, Debug, PartialEq)]
struct Forward {
    client: String,
    port: u16,
    description: String,
    seconds: u32,
}

struct Router {
    ip: String,
    forwards: BTreeMap<u16, Forward>,
    only_permanent: bool,
    /// Says 718 to every new forward.
    full: bool,
    /// Says 718 even to the one who holds the forward.
    strict: bool,
    /// Will not say who holds a forward.
    secretive: bool,
    /// Makes no forward and answers nonsense.
    muddled: bool,
    /// Keeps no description of a forward.
    forgetful: bool,
    /// Lists a second, dead WAN service before the working one.
    dead_first: bool,
    calls: Vec<String>,
}

fn soap(action: &str, inside: &str) -> (u16, String) {
    (
        200,
        format!(
            "<s:Envelope><s:Body><u:{action}Response>{inside}</u:{action}Response>\
             </s:Body></s:Envelope>"
        ),
    )
}
fn fault(code: u16) -> (u16, String) {
    (
        500,
        format!(
            "<s:Envelope><s:Body><s:Fault><detail><UPnPError><errorCode>{code}</errorCode></UPnPError></detail></s:Fault></s:Body></s:Envelope>"
        ),
    )
}

const DESCRIPTION: &str = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0"><device><serviceList>
<service><serviceType>urn:schemas-upnp-org:service:Layer3Forwarding:1</serviceType>
<controlURL>/other</controlURL></service></serviceList><deviceList><device><serviceList>
<service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>
<controlURL>/control</controlURL></service></serviceList></device></deviceList></device></root>"#;

impl Router {
    fn answer(&mut self, request: &str) -> (u16, String) {
        if request.starts_with("GET /desc.xml ") {
            let dead = "<service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:1\
                        </serviceType><controlURL>/dead</controlURL></service><service>";
            return match self.dead_first {
                true => (200, DESCRIPTION.replacen("<service>", dead, 1)),
                false => (200, DESCRIPTION.into()),
            };
        }
        // A WAN connection that is not in use has no address.
        if request.starts_with("POST /dead ") {
            return soap(
                "GetExternalIPAddress",
                "<NewExternalIPAddress>0.0.0.0</NewExternalIPAddress>",
            );
        }
        assert!(request.starts_with("POST /control "), "{request}");
        let action = request
            .split_once('#')
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap();
        self.calls.push(action.into());
        let value = |name| http::text(request, name).unwrap_or_default().to_owned();
        let port: u16 = value("NewExternalPort").parse().unwrap_or(0);
        match action {
            "GetExternalIPAddress" => soap(
                action,
                &format!("<NewExternalIPAddress>{}</NewExternalIPAddress>", self.ip),
            ),
            "GetSpecificPortMappingEntry" if self.secretive => fault(606),
            "GetSpecificPortMappingEntry" => match self.forwards.get(&port) {
                Some(f) => soap(
                    action,
                    &format!(
                        "<NewInternalPort>{}</NewInternalPort><NewInternalClient>{}</NewInternalClient>\
                         <NewPortMappingDescription>{}</NewPortMappingDescription>",
                        f.port, f.client, f.description
                    ),
                ),
                None => fault(714),
            },
            "AddPortMapping" if self.muddled => (500, "?".into()),
            "AddPortMapping" if self.strict && self.forwards.contains_key(&port) => fault(718),
            "AddPortMapping" => {
                let seconds = value("NewLeaseDuration").parse().unwrap();
                if self.only_permanent && seconds != 0 {
                    return fault(725);
                }
                if self.full {
                    return fault(718);
                }
                let forward = Forward {
                    client: value("NewInternalClient"),
                    port: value("NewInternalPort").parse().unwrap(),
                    description: match self.forgetful {
                        true => String::new(),
                        false => value("NewPortMappingDescription"),
                    },
                    seconds,
                };
                self.forwards.insert(port, forward);
                soap(action, "")
            }
            "DeletePortMapping" => match self.forwards.remove(&port) {
                Some(_) => soap(action, ""),
                None => fault(714),
            },
            _ => fault(401),
        }
    }
}

async fn read_request(stream: &mut tokio::net::TcpStream) -> String {
    let mut bytes = vec![];
    let mut buf = [0; 1024];
    loop {
        let n = stream.read(&mut buf).await.unwrap();
        bytes.extend_from_slice(&buf[..n]);
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length = head
                .lines()
                .find_map(|l| l.strip_prefix("Content-Length: "));
            if body.len() >= length.map_or(0, |l| l.parse().unwrap()) {
                return text;
            }
        }
        assert!(n > 0, "cut off: {text}");
    }
}

async fn router() -> (Net, Arc<Mutex<Router>>) {
    let (mut net, silent) = nowhere().await;
    let web = TcpListener::bind((LOCAL, 0)).await.unwrap();
    let location = format!("http://{}/desc.xml", web.local_addr().unwrap());
    // The silent socket becomes the SSDP responder.
    let ssdp = silent;
    net.ssdp = v4(ssdp.local_addr().unwrap());
    tokio::spawn(async move {
        let mut buf = [0; 2048];
        loop {
            let Ok((_, from)) = ssdp.recv_from(&mut buf).await else {
                continue;
            };
            let answer = format!("HTTP/1.1 200 OK\r\nLOCATION: {location}\r\n\r\n");
            let _ = ssdp.send_to(answer.as_bytes(), from).await;
        }
    });
    let state = Arc::new(Mutex::new(Router {
        ip: PUBLIC.to_string(),
        forwards: BTreeMap::new(),
        only_permanent: false,
        full: false,
        strict: false,
        secretive: false,
        muddled: false,
        forgetful: false,
        dead_first: false,
        calls: vec![],
    }));
    let shared = state.clone();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = web.accept().await.unwrap();
            let request = read_request(&mut stream).await;
            let (status, body) = shared.lock().unwrap().answer(&request);
            let reply = format!(
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes()).await;
        }
    });
    (net, state)
}

fn theirs() -> Forward {
    Forward {
        client: "192.168.1.9".into(),
        port: 7000,
        description: "velark".into(),
        seconds: 0,
    }
}

#[tokio::test]
async fn upnp_maps_with_an_end_and_removes() {
    let (net, state) = router().await;
    let mapping = open_in(&net).await.unwrap();
    assert_eq!(mapping.protocol(), Protocol::Upnp);
    assert_eq!(mapping.external(), (PUBLIC, 7000).into());
    assert!(!mapping.permanent());
    let ours = Forward {
        client: "127.0.0.1".into(),
        port: 7000,
        description: "velark".into(),
        seconds: 600,
    };
    assert_eq!(state.lock().unwrap().forwards[&7000], ours);
    mapping.close().await.unwrap();
    assert!(state.lock().unwrap().forwards.is_empty());
}

#[tokio::test]
async fn a_forward_of_another_computer_is_never_taken_or_removed() {
    let (net, state) = router().await;
    state.lock().unwrap().forwards.insert(7000, theirs());
    let mapping = open_in(&net).await.unwrap();
    assert_eq!(mapping.external(), (PUBLIC, 7001).into());
    // Somebody else gets our port while we run, as after a restart of the router.
    state.lock().unwrap().forwards.insert(7001, theirs());
    mapping.close().await.unwrap();
    let forwards = &state.lock().unwrap().forwards;
    assert_eq!(
        *forwards,
        BTreeMap::from([(7000, theirs()), (7001, theirs())])
    );
}

#[tokio::test]
async fn a_forward_is_only_removed_if_we_made_it() {
    let (net, state) = router().await;
    {
        let mut r = state.lock().unwrap();
        r.forwards.insert(7000, theirs());
        (r.secretive, r.muddled) = (true, true);
    }
    assert!(open_in(&net).await.is_err());
    assert_eq!(state.lock().unwrap().forwards.get(&7000), Some(&theirs()));
    // One that we did make goes, though the router still does not say whose it is.
    {
        let mut r = state.lock().unwrap();
        r.forwards.clear();
        r.muddled = false;
    }
    let mapping = open_in(&net).await.unwrap();
    assert_eq!(state.lock().unwrap().forwards.len(), 1);
    mapping.close().await.unwrap();
    assert!(state.lock().unwrap().forwards.is_empty());
}

#[tokio::test]
async fn a_forward_left_by_a_crash_is_taken_up_again() {
    let (net, state) = router().await;
    state.lock().unwrap().strict = true;
    let first = open_in(&net).await.unwrap();
    // As if the program had died: nothing is removed.
    std::mem::forget(first);
    let again = open_in(&net).await.unwrap();
    assert_eq!(again.external().port(), 7000);
    assert_eq!(state.lock().unwrap().forwards.len(), 1);
}

#[test]
fn an_empty_element_does_not_swallow_the_next() {
    let xml = "<a><b/><c>1</c><b>2</b><b x='1' /></a>";
    assert_eq!(http::elements(xml, "b").collect::<Vec<_>>(), ["2"]);
    assert_eq!(http::text("<URLBase/><x/>", "URLBase"), None);
}

#[tokio::test]
async fn only_so_many_ports_are_tried() {
    let (net, state) = router().await;
    state.lock().unwrap().full = true;
    assert_eq!(open_in(&net).await.err(), Some(Error::Conflict));
    let calls = &state.lock().unwrap().calls;
    assert_eq!(calls.iter().filter(|c| *c == "AddPortMapping").count(), 8);
}

#[tokio::test]
async fn a_forward_without_end_needs_to_be_allowed() {
    let (net, state) = router().await;
    state.lock().unwrap().only_permanent = true;
    assert_eq!(open_in(&net).await.err(), Some(Error::OnlyPermanent));
    assert!(state.lock().unwrap().forwards.is_empty());
    let allowed = Wish {
        permanent_ok: true,
        ..wish()
    };
    let mapping = open_on(net, allowed, 0).await.unwrap();
    assert!(mapping.permanent());
    assert_eq!(state.lock().unwrap().forwards[&7000].seconds, 0);
    mapping.close().await.unwrap();
    assert!(state.lock().unwrap().forwards.is_empty());
}

#[tokio::test]
async fn upnp_behind_a_second_router_makes_nothing() {
    let (net, state) = router().await;
    state.lock().unwrap().ip = "10.0.0.2".into();
    let inner = Ipv4Addr::new(10, 0, 0, 2);
    assert_eq!(open_in(&net).await.err(), Some(Error::NotPublic(inner)));
    assert_eq!(state.lock().unwrap().calls, ["GetExternalIPAddress"]);
}

#[tokio::test]
async fn dropping_a_mapping_removes_it_too() {
    let (net, state) = router().await;
    drop(open_in(&net).await.unwrap());
    let gone = async {
        while !state.lock().unwrap().forwards.is_empty() {
            sleep(Duration::from_millis(5)).await;
        }
    };
    timeout(Duration::from_secs(5), gone)
        .await
        .expect("still there");
}

#[tokio::test]
async fn upnp_renews_and_reports_a_new_address() {
    let (mut net, state) = router().await;
    net.renew.1 = Duration::from_millis(50);
    let mut mapping = open_in(&net).await.unwrap();
    // As after a restart of the router, which forgets everything.
    {
        let mut r = state.lock().unwrap();
        r.ip = MOVED.to_string();
        r.forwards.clear();
    }
    let moved = (MOVED, 7000).into();
    assert_eq!(event(&mut mapping).await, Event::Changed(moved));
    assert!(state.lock().unwrap().forwards.contains_key(&7000));
    mapping.close().await.unwrap();
}

#[tokio::test]
async fn a_renewal_without_a_clear_answer_keeps_the_forward_that_works() {
    let (mut net, state) = router().await;
    net.renew.1 = Duration::from_millis(30);
    let mut mapping = open_in(&net).await.unwrap();
    state.lock().unwrap().muddled = true;
    assert!(matches!(event(&mut mapping).await, Event::Failed(_)));
    sleep(Duration::from_millis(100)).await;
    assert!(state.lock().unwrap().forwards.contains_key(&7000));
}

#[tokio::test]
async fn a_router_that_keeps_no_description_gets_no_second_forward_and_no_leftover() {
    let (mut net, state) = router().await;
    net.renew.1 = Duration::from_millis(30);
    state.lock().unwrap().forgetful = true;
    let mapping = open_in(&net).await.unwrap();
    sleep(Duration::from_millis(200)).await;
    let open: Vec<u16> = state.lock().unwrap().forwards.keys().copied().collect();
    assert_eq!(open, [7000]);
    mapping.close().await.unwrap();
    assert!(state.lock().unwrap().forwards.is_empty());
}

#[tokio::test]
async fn after_a_failed_renewal_the_working_service_of_two_is_found_again() {
    let (mut net, state) = router().await;
    net.renew.1 = Duration::from_millis(30);
    state.lock().unwrap().dead_first = true;
    let mut mapping = open_in(&net).await.unwrap();
    state.lock().unwrap().muddled = true;
    assert!(matches!(event(&mut mapping).await, Event::Failed(_)));
    state.lock().unwrap().muddled = false;
    let back = Event::Recovered((PUBLIC, 7000).into());
    assert_eq!(event(&mut mapping).await, back);
    mapping.close().await.unwrap();
    assert!(state.lock().unwrap().forwards.is_empty());
}

// ---- what comes from the network ----

#[test]
fn only_the_router_that_answered_is_believed() {
    let mut net = Net::real();
    let ip = Ipv4Addr::new(192, 168, 1, 1);
    let at = |location: &str, from, trusted: &[Ipv4Addr]| {
        let answer = format!("HTTP/1.1 200 OK\r\nlocation:{location}\r\n\r\n");
        upnp::location(&net, trusted, answer.as_bytes(), from).is_some()
    };
    assert!(at("http://192.168.1.1:5000/d.xml", ip, &[]));
    assert!(at("http://192.168.1.1/d.xml", ip, &[ip]));
    for bad in [
        "http://192.168.1.2/d.xml",
        "http://93.184.7.7/d.xml",
        "http://router.example/d.xml",
        "http://user@192.168.1.1/d.xml",
        "https://192.168.1.1/d.xml",
        "http://192.168.1.1:0/d.xml",
        "http://192.168.1.1:99999/d.xml",
        "http://192.168.1.1/d .xml",
        "file:///etc/passwd",
    ] {
        assert!(!at(bad, ip, &[]), "{bad}");
    }
    // Neither a stranger on the internet nor a neighbour who is not the gateway.
    assert!(!at("http://93.184.7.7/d.xml", PUBLIC, &[]));
    assert!(!at("http://127.0.0.1/d.xml", LOCAL, &[]));
    assert!(!at(
        "http://192.168.1.1/d.xml",
        ip,
        &[Ipv4Addr::new(192, 168, 1, 254)]
    ));
    net.loopback = true;
    assert!(upnp::location(&net, &[], b"NOTIFY * HTTP/1.1\r\n\r\n", LOCAL).is_none());
    assert!(upnp::location(&net, &[], &[0xff; 100], LOCAL).is_none());
}

#[test]
fn a_description_cannot_send_us_elsewhere() {
    let base = http::url("http://192.168.1.1:80/desc.xml").unwrap();
    let with = |control: &str| {
        let xml = format!(
            "<service><serviceType>urn:schemas-upnp-org:service:WANPPPConnection:1</serviceType>\
             <controlURL>{control}</controlURL></service>"
        );
        upnp::services(&base, &xml)
    };
    assert_eq!(with("ctl")[0].1.path, "/ctl");
    assert_eq!(with("http://192.168.1.1:49000/c")[0].1.addr.port(), 49000);
    for bad in [
        "http://192.168.1.2/c",
        "//192.168.1.2/c",
        "https://192.168.1.1/c",
        "/c\r\nHost: evil",
        "/c d",
        "&xxe;",
        "<a/>",
    ] {
        assert!(with(bad).is_empty(), "{bad:?}");
    }
}

#[test]
fn broken_xml_ends_in_nothing_and_quickly() {
    for bad in [
        "",
        "<",
        "<<<<>>>>",
        "</a>",
        "<a",
        "<a><b></a>",
        "<service>",
        "é<é>é",
    ] {
        assert_eq!(http::text(bad, "service"), None, "{bad}");
    }
    let open = "<service>".repeat(http::MAX / 9);
    let many = "<service></service>".repeat(http::MAX / 19);
    let start = std::time::Instant::now();
    assert_eq!(http::elements(&open, "service").count(), 0);
    assert_eq!(http::elements(&many, "service").count(), http::MAX / 19);
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(http::text("<a:x y=\"1\"> hi </a:x>", "x"), Some("hi"));
    assert_eq!(
        http::escape("<a b='&'>\""),
        "&lt;a b=&apos;&amp;&apos;&gt;&quot;"
    );
}

#[test]
fn broken_http_is_refused_or_waited_for() {
    let parse = |s: &str| http::response(s.as_bytes(), false);
    assert_eq!(
        parse("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi"),
        Ok(Some((200, "hi".into())))
    );
    let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
    assert_eq!(
        parse(&format!("{chunked}2\r\nhi\r\n0\r\n\r\n")),
        Ok(Some((200, "hi".into())))
    );
    assert_eq!(parse(&format!("{chunked}2\r\nh")), Ok(None));
    assert_eq!(
        parse("HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nhi"),
        Ok(None)
    );
    assert_eq!(parse("HTTP/1.1 200"), Ok(None));
    for bad in [
        format!("{chunked}ffffffffffffffff\r\n"),
        format!("{chunked}zz\r\n"),
        "HTTP/1.1 200 OK\r\nContent-Length: 99999999999\r\n\r\n".into(),
        "HTTP/1.1 200 OK\r\nContent-Length: -1\r\n\r\n".into(),
        "SSH-2.0\r\n\r\n".into(),
        "HTTP/1.1 lots\r\n\r\n".into(),
    ] {
        assert!(parse(&bad).is_err(), "{bad:?}");
    }
}

/// A server that sends `reply` again and again, or nothing, and keeps the line open.
async fn bad_server(reply: &'static [u8], times: usize) -> http::Url {
    let web = TcpListener::bind((LOCAL, 0)).await.unwrap();
    let url = http::url(&format!("http://{}/", web.local_addr().unwrap())).unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = web.accept().await.unwrap();
        read_request(&mut stream).await;
        for _ in 0..times {
            if stream.write_all(reply).await.is_err() {
                break;
            }
        }
        sleep(Duration::from_secs(60)).await;
    });
    url
}

#[tokio::test]
async fn an_endless_or_stuck_reply_is_given_up() {
    let wait = Duration::from_millis(300);
    let get = |url: http::Url| async move { http::send(&url, "", "", wait).await };
    let redirect = bad_server(
        b"HTTP/1.1 302 Found\r\nLocation: http://93.184.7.7/\r\nContent-Length: 0\r\n\r\n",
        1,
    )
    .await;
    assert_eq!(get(redirect).await.unwrap().0, 302);
    let endless = bad_server(&[b'a'; 4096], 100_000).await;
    let flood = http::send(&endless, "", "", Duration::from_secs(10)).await;
    assert_eq!(flood.err(), Some(Error::BadReply("too long")));
    let stuck = bad_server(b"HTTP/1.1 200 OK\r\n", 1).await;
    assert_eq!(get(stuck).await.err(), Some(Error::BadReply("too slow")));
}

#[test]
fn addresses_of_the_internet_are_told_from_the_rest() {
    let public = |s: &str| is_public(s.parse().unwrap());
    for ip in [
        "93.184.7.7",
        "1.1.1.1",
        "100.63.255.255",
        "100.128.0.0",
        "172.32.0.1",
    ] {
        assert!(public(ip), "{ip}");
    }
    for ip in [
        "0.0.0.0",
        "10.1.1.1",
        "100.64.0.0",
        "100.127.255.255",
        "127.0.0.1",
        "169.254.1.1",
        "172.16.0.1",
        "192.0.0.2",
        "192.0.2.1",
        "192.168.0.1",
        "198.18.0.1",
        "198.19.0.1",
        "198.51.100.1",
        "203.0.113.1",
        "224.0.0.1",
        "240.0.0.1",
        "255.255.255.255",
    ] {
        assert!(!public(ip), "{ip}");
    }
}

#[test]
fn the_routing_tables_of_the_systems_are_read() {
    let windows = "\
===========================================================================
Active Routes:
Network Destination        Netmask          Gateway       Interface  Metric
          0.0.0.0          0.0.0.0         10.8.0.1         10.8.0.2    300
          0.0.0.0          0.0.0.0      192.168.1.1     192.168.1.5     25
          0.0.0.0          0.0.0.0         On-link      192.168.9.5      1
===========================================================================
Persistent Routes:
          0.0.0.0          0.0.0.0      192.168.7.7       1
";
    let first = Ipv4Addr::new(192, 168, 1, 1);
    let second = Ipv4Addr::new(10, 8, 0, 1);
    assert_eq!(gateway::from_windows(windows), [first, second]);
    let hex = |ip: Ipv4Addr| format!("{:08X}", u32::from_ne_bytes(ip.octets()));
    let proc = format!(
        "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\n\
         eth0\t00000000\t{}\t0003\t0\t0\t100\t00000000\n\
         eth0\t0000A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\n\
         bad\tzz\n",
        hex(first)
    );
    assert_eq!(gateway::from_proc(&proc), [first]);
    let bsd = "   route to: default\n    gateway: 192.168.1.1\n  interface: en0\n";
    assert_eq!(gateway::from_bsd(bsd), [first]);
}

#[test]
fn ports_to_try_differ_and_wrap() {
    assert_eq!(upnp::candidates(9000, 7000)[..3], [9000, 7000, 9001]);
    let mut ports = upnp::candidates(65535, 65535);
    assert_eq!(ports[..2], [65535, 1024]);
    ports.sort_unstable();
    ports.dedup();
    assert_eq!(ports.len(), 8);
}

/// A small generator of numbers, so that a failure can be found again.
fn random(seed: &mut u64) -> usize {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed as usize
}

#[test]
fn mangled_replies_never_stop_the_program() {
    let base = http::url("http://192.168.1.1/d.xml").unwrap();
    let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\n\r\n";
    let ssdp = "HTTP/1.1 200 OK\r\nLOCATION: http://192.168.1.1:5/d.xml\r\n\r\n";
    let table = "eth0 00000000 0101A8C0 0003 0 0 100 00000000\n gateway: 192.168.1.1\n";
    let good = [chunked, ssdp, table, DESCRIPTION, "http://192.168.1.1:80/a"];
    let pieces = [
        "<", ">", "/", ":", "\r\n", "é", "&", "ffff", "-1", " ", "\0", "http://",
    ];
    let mut seed = 1;
    let net = Net::real();
    let ip = Ipv4Addr::new(192, 168, 1, 1);
    for round in 0..20_000 {
        let mut text: Vec<u8> = good[round % good.len()].into();
        for _ in 0..1 + random(&mut seed) % 6 {
            let at = random(&mut seed) % (text.len() + 1);
            let end = (at + random(&mut seed) % 20).min(text.len());
            let new = match random(&mut seed) % 3 {
                0 => vec![],
                1 => pieces[random(&mut seed) % pieces.len()].into(),
                _ => vec![random(&mut seed) as u8],
            };
            text.splice(at..end, new);
        }
        let _ = http::response(&text, round % 2 == 0);
        upnp::location(&net, &[], &text, ip);
        let text = String::from_utf8_lossy(&text);
        upnp::services(&base, &text);
        http::url(&text);
        http::join(&base, &text);
        gateway::from_proc(&text);
        gateway::from_windows(&text);
        gateway::from_bsd(&text);
    }
}
