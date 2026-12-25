//! Ask the home router to forward one UDP port to this computer, so that others can reach a
//! program here over the internet. It speaks PCP (RFC 6887), NAT-PMP (RFC 6886) and UPnP
//! IGD. Every mapping has an end and is renewed while the [`Mapping`] lives.
//!
//! IPv4 only. Whoever else is in the local network can lie to these protocols, so an
//! address from here is where to *try*, never proof of anything.
#![forbid(unsafe_code)]

mod gateway;
mod http;
mod pmp;
#[cfg(test)]
mod tests;
mod upnp;

use std::{
    fmt, io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
    time::sleep,
};

/// Which way the router was asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Pcp,
    NatPmp,
    Upnp,
}
impl fmt::Display for Protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Pcp => "PCP",
            Self::NatPmp => "NAT-PMP",
            Self::Upnp => "UPnP",
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// No router answered. It may not know any of the protocols, or have them off.
    NoRouter,
    /// The router's own address is not one of the internet: a second router, or the
    /// provider shares one address among customers (carrier NAT). Forwarding cannot help.
    NotPublic(Ipv4Addr),
    /// The router only makes forwards that never end, see [`Options::allow_permanent`].
    OnlyPermanent,
    /// Every external port that was tried belongs to somebody else.
    Conflict,
    /// The router said no, with its own error code.
    Refused(u16),
    /// The router answered something that makes no sense.
    BadReply(&'static str),
    /// Port 0 cannot be forwarded.
    NoPort,
    Io(io::ErrorKind),
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoRouter => f.write_str("no router answered"),
            Self::NotPublic(ip) => {
                write!(
                    f,
                    "the router's address {ip} is not reachable from the internet"
                )
            }
            Self::OnlyPermanent => f.write_str("the router only forwards ports forever"),
            Self::Conflict => f.write_str("the ports that were tried are taken"),
            Self::Refused(code) => write!(f, "the router refused, error {code}"),
            Self::BadReply(what) => write!(f, "the router sent a broken reply: {what}"),
            Self::NoPort => f.write_str("port 0 cannot be forwarded"),
            Self::Io(kind) => write!(f, "network error: {kind}"),
        }
    }
}
impl std::error::Error for Error {}
impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e.kind())
    }
}
impl Error {
    /// Of the failures of several protocols, the one that tells the user most.
    fn weight(&self) -> u8 {
        match self {
            Self::NotPublic(_) => 6,
            Self::OnlyPermanent => 5,
            Self::Conflict => 4,
            Self::Refused(_) => 3,
            Self::BadReply(_) => 2,
            Self::Io(_) => 1,
            _ => 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// Accept a forward that never ends from a router that knows no other kind. It is
    /// removed by [`Mapping::close`], but a crash leaves it on the router. Off by default.
    pub allow_permanent: bool,
}

/// What happened to a mapping after it was made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Others now have to use this address.
    Changed(SocketAddr),
    /// It could not be renewed. It is tried again, but may run out meanwhile.
    Failed(Error),
    /// It works again, at this address.
    Recovered(SocketAddr),
}

/// Whether an address can be reached from anywhere on the internet.
pub fn is_public(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    let shared = a == 100 && (64..128).contains(&b);
    let benchmark = a == 198 && (b == 18 || b == 19);
    let protocols = a == 192 && b == 0 && c == 0;
    !(a == 0
        || a >= 224
        || shared
        || benchmark
        || protocols
        || ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_documentation())
}

/// Where the router is looked for and how long for. Tests point all of it at loopback.
#[derive(Clone)]
struct Net {
    /// `None` asks the operating system.
    gateways: Option<Vec<SocketAddrV4>>,
    ssdp: SocketAddrV4,
    /// The waits for an answer to each PCP datagram. NAT-PMP gets one fewer.
    tries: Vec<Duration>,
    ssdp_wait: Duration,
    http_wait: Duration,
    /// Bounds on the time between renewals, whatever the router says.
    renew: (Duration, Duration),
    /// Tests only: a router on 127.0.0.1 is believed.
    loopback: bool,
}
impl Net {
    fn real() -> Self {
        Self {
            gateways: None,
            ssdp: SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 1900),
            tries: [250, 500, 1000].map(Duration::from_millis).to_vec(),
            ssdp_wait: Duration::from_secs(2),
            http_wait: Duration::from_secs(4),
            renew: (Duration::from_secs(5), Duration::from_secs(12 * 3600)),
            loopback: false,
        }
    }

    /// Whether an address may be a router in our own network.
    fn is_local(&self, ip: Ipv4Addr) -> bool {
        ip.is_private() || ip.is_link_local() || (self.loopback && ip.is_loopback())
    }
}

/// What is asked for, the same at every renewal.
#[derive(Clone, Copy)]
struct Wish {
    local_port: u16,
    seconds: u32,
    permanent_ok: bool,
}

/// What the router gave. `seconds` is 0 for a forward without an end.
#[derive(Clone, Copy, Debug)]
struct Granted {
    ip: Ipv4Addr,
    port: u16,
    seconds: u32,
}

/// The way to one router, kept for renewing and removing.
enum Hole {
    Pcp(pmp::Pcp),
    NatPmp(pmp::NatPmp),
    Upnp(upnp::Router),
}
impl Hole {
    fn protocol(&self) -> Protocol {
        match self {
            Self::Pcp(_) => Protocol::Pcp,
            Self::NatPmp(_) => Protocol::NatPmp,
            Self::Upnp(_) => Protocol::Upnp,
        }
    }

    /// Make or renew the forward, at `port` if it is free.
    async fn map(&mut self, net: &Net, wish: Wish, port: u16) -> Result<Granted, Error> {
        match self {
            Self::Pcp(pcp) => pcp.map(net, wish, port).await,
            Self::NatPmp(natpmp) => natpmp.map(net, wish, port).await,
            Self::Upnp(router) => router.map(net, wish, port).await,
        }
    }

    async fn unmap(&self, net: &Net, wish: Wish, port: u16) -> Result<(), Error> {
        match self {
            Self::Pcp(pcp) => pcp.unmap(net, wish).await,
            Self::NatPmp(natpmp) => natpmp.unmap(net, wish).await,
            Self::Upnp(router) => router.unmap(net, wish, port).await,
        }
    }
}

/// A forwarded port. It is renewed until [`close`](Self::close) removes it. Dropping it also
/// removes it, if the runtime lives long enough for that.
pub struct Mapping {
    protocol: Protocol,
    permanent: bool,
    external: watch::Receiver<SocketAddr>,
    events: mpsc::Receiver<Event>,
    stop: oneshot::Sender<()>,
    task: JoinHandle<Result<(), Error>>,
}
impl Mapping {
    /// Where others reach the port now.
    pub fn external(&self) -> SocketAddr {
        *self.external.borrow()
    }

    pub fn protocol(&self) -> Protocol {
        self.protocol
    }

    /// Whether the router was made to keep it forever when it was opened, which only happens
    /// if allowed.
    pub fn permanent(&self) -> bool {
        self.permanent
    }

    /// Waits for news. Safe to drop and call again. If nobody listens, only the oldest few
    /// are kept, and [`external`](Self::external) is still right.
    pub async fn next_event(&mut self) -> Option<Event> {
        self.events.recv().await
    }

    /// Remove the forward from the router.
    pub async fn close(self) -> Result<(), Error> {
        let _ = self.stop.send(());
        self.task
            .await
            .unwrap_or(Err(Error::Io(io::ErrorKind::Interrupted)))
    }
}

/// Forward UDP from the router to `local_port` of this computer. The router is asked for
/// `wanted_external_port` (0 means the same as `local_port`) and may give another. It ends
/// after `lifetime` (a minute to a day) unless renewed, which the [`Mapping`] does.
pub async fn open(
    local_port: u16,
    wanted_external_port: u16,
    lifetime: Duration,
) -> Result<Mapping, Error> {
    open_with(
        local_port,
        wanted_external_port,
        lifetime,
        Options::default(),
    )
    .await
}

pub async fn open_with(
    local_port: u16,
    wanted_external_port: u16,
    lifetime: Duration,
    options: Options,
) -> Result<Mapping, Error> {
    let wish = Wish {
        local_port,
        seconds: lifetime.as_secs().clamp(60, 86_400) as u32,
        permanent_ok: options.allow_permanent,
    };
    open_on(Net::real(), wish, wanted_external_port).await
}

async fn open_on(net: Net, wish: Wish, wanted: u16) -> Result<Mapping, Error> {
    if wish.local_port == 0 {
        return Err(Error::NoPort);
    }
    let wanted = if wanted == 0 { wish.local_port } else { wanted };
    let (hole, granted) = find(&net, wish, wanted).await?;
    let protocol = hole.protocol();
    let at = SocketAddr::from((granted.ip, granted.port));
    let (external_tx, external) = watch::channel(at);
    let (events_tx, events) = mpsc::channel(8);
    let (stop, stopped) = oneshot::channel();
    let keeper = Keeper {
        net,
        wish,
        hole,
        granted,
        external: external_tx,
        events: events_tx,
    };
    Ok(Mapping {
        protocol,
        permanent: granted.seconds == 0,
        external,
        events,
        stop,
        task: tokio::spawn(keeper.run(stopped)),
    })
}

/// A forward to an address that the internet cannot reach is of no use, so it goes again.
async fn keep_if_public(
    net: &Net,
    wish: Wish,
    hole: Hole,
    granted: Granted,
) -> Result<(Hole, Granted), Error> {
    if is_public(granted.ip) {
        return Ok((hole, granted));
    }
    // The answer that matters is why it failed. What is left ends by itself.
    let _ = hole.unmap(net, wish, granted.port).await;
    Err(Error::NotPublic(granted.ip))
}

/// Try the protocols in turn: PCP, NAT-PMP, then UPnP.
async fn find(net: &Net, wish: Wish, wanted: u16) -> Result<(Hole, Granted), Error> {
    let mut worst = Error::NoRouter;
    let mut note = |e: Error| {
        if e.weight() > worst.weight() {
            worst = e;
        }
    };
    let known = match &net.gateways {
        Some(gateways) => gateways.clone(),
        None => gateway::default_gateways()
            .await
            .into_iter()
            .filter(|ip| net.is_local(*ip))
            .map(|ip| SocketAddrV4::new(ip, pmp::PORT))
            .collect(),
    };
    let asked = if known.is_empty() && net.gateways.is_none() {
        gateway::guesses(net)
    } else {
        known.clone()
    };
    for gateway in asked {
        let mut hole = Hole::Pcp(pmp::Pcp::new(gateway));
        let mut result = hole.map(net, wish, wanted).await;
        if let Err(e) = result {
            note(e);
            hole = Hole::NatPmp(pmp::NatPmp::new(gateway));
            result = hole.map(net, wish, wanted).await;
        }
        match result {
            Ok(granted) => return keep_if_public(net, wish, hole, granted).await,
            // Behind a second router, and UPnP would only say the same.
            Err(e @ Error::NotPublic(_)) => return Err(e),
            Err(e) => note(e),
        }
    }
    // Only the default gateway is believed, if the system told us which it is.
    let trusted: Vec<Ipv4Addr> = known.iter().map(|g| *g.ip()).collect();
    match upnp::discover(net, &trusted).await {
        Ok(routers) => {
            for router in routers {
                let mut hole = Hole::Upnp(router);
                match hole.map(net, wish, wanted).await {
                    Ok(granted) => return keep_if_public(net, wish, hole, granted).await,
                    Err(e) => note(e),
                }
            }
        }
        Err(e) => note(e),
    }
    Err(worst)
}

/// The task behind a [`Mapping`].
struct Keeper {
    net: Net,
    wish: Wish,
    hole: Hole,
    granted: Granted,
    external: watch::Sender<SocketAddr>,
    events: mpsc::Sender<Event>,
}
impl Keeper {
    fn lifetime(&self) -> u32 {
        match self.granted.seconds {
            0 => self.wish.seconds,
            seconds => seconds.min(self.wish.seconds),
        }
    }

    async fn run(mut self, mut stopped: oneshot::Receiver<()>) -> Result<(), Error> {
        let mut failing = false;
        loop {
            // Half way to the end, and more often while it fails.
            let part = if failing { 8 } else { 2 };
            let (least, most) = self.net.renew;
            let wait = Duration::from_secs(self.lifetime().into()) / part;
            tokio::select! {
                _ = &mut stopped => break,
                () = sleep(wait.max(least).min(most)) => {}
            }
            failing = !self.renew(failing).await;
        }
        self.hole
            .unmap(&self.net, self.wish, self.granted.port)
            .await
    }

    /// Find the UPnP router anew and ask each of its services, since one of them may not
    /// be in use. `None` if there is nothing to ask.
    async fn look_again(&mut self, port: u16) -> Option<Result<Granted, Error>> {
        let Hole::Upnp(old) = &self.hole else {
            return None;
        };
        let routers = upnp::discover(&self.net, &[old.address()]).await.ok()?;
        let (mut result, mut same) = (None, None);
        for mut router in routers {
            let Hole::Upnp(old) = &self.hole else {
                return result;
            };
            router.follows(old);
            let got = router.map(&self.net, self.wish, port).await;
            if got.is_ok() {
                self.hole = Hole::Upnp(router);
                return Some(got);
            }
            if router.is_again(old) {
                same = Some(router);
            }
            result = Some(got);
        }
        // Where it is now, for the next renewal and for removing.
        if let Some(router) = same {
            self.hole = Hole::Upnp(router);
        }
        result
    }

    /// Returns whether the forward is good.
    async fn renew(&mut self, was_failing: bool) -> bool {
        let port = self.granted.port;
        let mut result = self.hole.map(&self.net, self.wish, port).await;
        // A router that restarted may serve UPnP at another place.
        if result.is_err() {
            result = self.look_again(port).await.unwrap_or(result);
        }
        let result = match result {
            Ok(g) if !is_public(g.ip) => {
                // Of no use. It is made again once the router is on the internet again.
                let _ = self.hole.unmap(&self.net, self.wish, g.port).await;
                Err(Error::NotPublic(g.ip))
            }
            result => result,
        };
        match result {
            Ok(granted) => {
                self.granted = granted;
                let at = SocketAddr::from((granted.ip, granted.port));
                let moved = self.external.send_replace(at) != at;
                if was_failing {
                    let _ = self.events.try_send(Event::Recovered(at));
                } else if moved {
                    let _ = self.events.try_send(Event::Changed(at));
                }
                true
            }
            Err(e) => {
                if !was_failing {
                    let _ = self.events.try_send(Event::Failed(e));
                }
                false
            }
        }
    }
}
