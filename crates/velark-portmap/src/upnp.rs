//! UPnP IGD: find the router by SSDP, read its description and call its WAN service.
use crate::{Error, Granted, Net, Wish, gateway, http};
use std::net::{Ipv4Addr, SocketAddr};
use tokio::{net::UdpSocket, time::Instant, time::timeout_at};

/// Marks our own forwards, which alone may be taken over.
pub const DESCRIPTION: &str = "velark";
/// The services that can forward, the best first.
const SERVICES: [&str; 3] = [
    "urn:schemas-upnp-org:service:WANIPConnection:2",
    "urn:schemas-upnp-org:service:WANIPConnection:1",
    "urn:schemas-upnp-org:service:WANPPPConnection:1",
];
const PORTS_TRIED: usize = 8;
/// Answers looked at, and routers asked for their description.
const ANSWERS: usize = 32;
const ROUTERS: usize = 4;

/// One WAN service of a router.
pub struct Router {
    control: http::Url,
    service: &'static str,
    /// Our address as the router sees it.
    me: Ipv4Addr,
    /// Where we made a forward. It is known as ours there even if the router does not
    /// keep its description.
    made: Option<u16>,
}

/// What the router holds at one external port.
#[derive(Debug, PartialEq)]
enum Entry {
    Free,
    Ours,
    Theirs,
    /// It would not say.
    Unknown,
}

/// The `LOCATION` of an SSDP answer, if it is one to believe: on the very computer that
/// answered, and that one a router of our own network.
pub fn location(
    net: &Net,
    trusted: &[Ipv4Addr],
    answer: &[u8],
    from: Ipv4Addr,
) -> Option<http::Url> {
    let answer = std::str::from_utf8(answer).ok()?;
    let mut lines = answer.lines();
    lines.next()?.starts_with("HTTP/1.1 200").then_some(())?;
    let value = lines.find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("location")
            .then_some(value)
    })?;
    let url = http::url(value.trim())?;
    let known = trusted.is_empty() || trusted.contains(&from);
    (known && net.is_local(from) && *url.addr.ip() == from).then_some(url)
}

/// Ask who is there and return the WAN services of those to believe.
pub async fn discover(net: &Net, trusted: &[Ipv4Addr]) -> Result<Vec<Router>, Error> {
    let towards = trusted.first().copied().unwrap_or(*net.ssdp.ip());
    let me = gateway::address_towards(towards).ok_or(Error::NoRouter)?;
    // Bound to the address in the router's network, so the question leaves that way.
    let socket = UdpSocket::bind((me, 0)).await?;
    for version in [1, 2] {
        let question = format!(
            "M-SEARCH * HTTP/1.1\r\nHOST: {}\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\n\
             ST: urn:schemas-upnp-org:device:InternetGatewayDevice:{version}\r\n\r\n",
            net.ssdp
        );
        socket.send_to(question.as_bytes(), net.ssdp).await?;
    }
    let end = Instant::now() + net.ssdp_wait;
    let (mut seen, mut buf) = (vec![], [0; 2048]);
    let mut worst = Error::NoRouter;
    for _ in 0..ANSWERS {
        let Ok(answer) = timeout_at(end, socket.recv_from(&mut buf)).await else {
            break;
        };
        // Windows reports here what became of earlier datagrams.
        let Ok((n, SocketAddr::V4(from))) = answer else {
            continue;
        };
        let Some(url) = location(net, trusted, &buf[..n], *from.ip()) else {
            continue;
        };
        if seen.contains(&url) {
            continue;
        }
        seen.push(url.clone());
        match describe(net, &url).await {
            // The first that can do it is enough.
            Ok(routers) if !routers.is_empty() => return Ok(routers),
            Ok(_) => {}
            Err(e) => worst = e,
        }
        if seen.len() == ROUTERS {
            break;
        }
    }
    Err(worst)
}

async fn describe(net: &Net, url: &http::Url) -> Result<Vec<Router>, Error> {
    let (status, body, me) = http::send(url, "", "", net.http_wait).await?;
    if status != 200 {
        return Err(Error::BadReply("no description"));
    }
    Ok(services(url, &body)
        .into_iter()
        .map(|(service, control)| Router {
            control,
            service,
            me,
            made: None,
        })
        .collect())
}

/// The WAN services in a description, the best first.
pub fn services(location: &http::Url, xml: &str) -> Vec<(&'static str, http::Url)> {
    let base = http::text(xml, "URLBase")
        .and_then(|base| http::join(location, base))
        .unwrap_or_else(|| location.clone());
    let listed: Vec<_> = http::elements(xml, "service").take(32).collect();
    let mut found = vec![];
    for wanted in SERVICES {
        for service in &listed {
            if http::text(service, "serviceType") != Some(wanted) {
                continue;
            }
            let control = http::text(service, "controlURL");
            if let Some(url) = control.and_then(|c| http::join(&base, c))
                && found.len() < ROUTERS
            {
                found.push((wanted, url));
            }
        }
    }
    found
}

impl Router {
    pub fn address(&self) -> Ipv4Addr {
        *self.control.addr.ip()
    }

    /// The reply to one SOAP call. A fault of the router becomes [`Error::Refused`].
    async fn call(
        &self,
        net: &Net,
        action: &str,
        arguments: &[(&str, String)],
    ) -> Result<String, Error> {
        let arguments: String = arguments
            .iter()
            .map(|(name, value)| format!("<{name}>{}</{name}>", http::escape(value)))
            .collect();
        let service = self.service;
        let body = format!(
            "<?xml version=\"1.0\"?>\r\n\
             <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
             s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
             <s:Body><u:{action} xmlns:u=\"{service}\">{arguments}</u:{action}></s:Body>\
             </s:Envelope>\r\n"
        );
        let head = format!(
            "Content-Type: text/xml; charset=\"utf-8\"\r\nSOAPAction: \"{service}#{action}\"\r\n"
        );
        let (status, reply, _) = http::send(&self.control, &head, &body, net.http_wait).await?;
        match status {
            200 => Ok(reply),
            _ => Err(http::text(&reply, "errorCode")
                .and_then(|code| code.parse().ok())
                .map_or(Error::BadReply("an error without a code"), Error::Refused)),
        }
    }

    fn port_arguments(port: u16) -> Vec<(&'static str, String)> {
        vec![
            ("NewRemoteHost", String::new()),
            ("NewExternalPort", port.to_string()),
            ("NewProtocol", "UDP".into()),
        ]
    }

    async fn entry(&self, net: &Net, wish: Wish, port: u16) -> Result<Entry, Error> {
        let arguments = Self::port_arguments(port);
        match self
            .call(net, "GetSpecificPortMappingEntry", &arguments)
            .await
        {
            Ok(reply) => {
                let is = |name, value: String| http::text(&reply, name) == Some(value.as_str());
                let ours = is("NewInternalClient", self.me.to_string())
                    && is("NewInternalPort", wish.local_port.to_string())
                    && (self.made == Some(port)
                        || is("NewPortMappingDescription", DESCRIPTION.into()));
                Ok(if ours { Entry::Ours } else { Entry::Theirs })
            }
            // NoSuchEntryInArray.
            Err(Error::Refused(714)) => Ok(Entry::Free),
            Err(Error::Refused(_)) => Ok(Entry::Unknown),
            Err(e) => Err(e),
        }
    }

    async fn add(&self, net: &Net, wish: Wish, port: u16, seconds: u32) -> Result<(), Error> {
        let mut arguments = Self::port_arguments(port);
        arguments.extend([
            ("NewInternalPort", wish.local_port.to_string()),
            ("NewInternalClient", self.me.to_string()),
            ("NewEnabled", "1".into()),
            ("NewPortMappingDescription", DESCRIPTION.into()),
            ("NewLeaseDuration", seconds.to_string()),
        ]);
        self.call(net, "AddPortMapping", &arguments).await.map(drop)
    }

    pub async fn map(&mut self, net: &Net, wish: Wish, port: u16) -> Result<Granted, Error> {
        let reply = self.call(net, "GetExternalIPAddress", &[]).await?;
        let ip: Ipv4Addr = http::text(&reply, "NewExternalIPAddress")
            .and_then(|ip| ip.parse().ok())
            .ok_or(Error::BadReply("no external address"))?;
        // Nothing is made on a router that is itself behind another.
        if !crate::is_public(ip) {
            return Err(Error::NotPublic(ip));
        }
        for port in candidates(port, wish.local_port) {
            let entry = self.entry(net, wish, port).await?;
            if entry == Entry::Theirs {
                continue;
            }
            let mut seconds = wish.seconds;
            let mut added = self.add(net, wish, port, seconds).await;
            // OnlyPermanentLeasesSupported.
            if added == Err(Error::Refused(725)) {
                if !wish.permanent_ok {
                    return Err(Error::OnlyPermanent);
                }
                seconds = 0;
                added = self.add(net, wish, port, seconds).await;
            }
            // Some routers do not even let its owner renew one, or take it up after a crash.
            if added == Err(Error::Refused(718)) && entry == Entry::Ours {
                self.delete(net, port).await?;
                added = self.add(net, wish, port, seconds).await;
            }
            match added {
                Ok(()) => {
                    self.made = Some(port);
                    return Ok(Granted { ip, port, seconds });
                }
                // Taken, or only the same port inside and out will do.
                Err(Error::Refused(718 | 724)) => {}
                Err(e) => {
                    // It may have been made and only the answer lost. Not if we held the
                    // port before: that would remove a forward that works.
                    let lost = !matches!(e, Error::Refused(_));
                    if lost && entry != Entry::Ours {
                        self.made = Some(port);
                        if self.entry(net, wish, port).await == Ok(Entry::Ours) {
                            let _ = self.delete(net, port).await;
                        }
                    }
                    return Err(e);
                }
            }
        }
        Err(Error::Conflict)
    }

    /// The same service as `old` of a router found again, which may answer elsewhere now.
    pub fn is_again(&self, old: &Router) -> bool {
        self.control.path == old.control.path
    }

    /// Take over what `old` knows about our forward.
    pub fn follows(&mut self, old: &Router) {
        self.made = old.made;
    }

    /// Removes the forward that we made at `port`, unless it has become somebody else's.
    pub async fn unmap(&self, net: &Net, wish: Wish, port: u16) -> Result<(), Error> {
        if matches!(
            self.entry(net, wish, port).await?,
            Entry::Free | Entry::Theirs
        ) {
            return Ok(());
        }
        self.delete(net, port).await
    }

    async fn delete(&self, net: &Net, port: u16) -> Result<(), Error> {
        let arguments = Self::port_arguments(port);
        self.call(net, "DeletePortMapping", &arguments)
            .await
            .map(drop)
    }
}

/// The wanted port, the local one, then those after the wanted one.
pub fn candidates(wanted: u16, local: u16) -> Vec<u16> {
    let mut ports = vec![wanted];
    if local != wanted {
        ports.push(local);
    }
    let mut port = wanted;
    while ports.len() < PORTS_TRIED {
        // Past the end it starts again above the ports of the system.
        port = port.checked_add(1).unwrap_or(1024);
        if !ports.contains(&port) {
            ports.push(port);
        }
    }
    ports
}
