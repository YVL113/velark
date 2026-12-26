//! One session that carries all four kinds, over velark-native and over Quinn.
use crate::load::{CHUNK, INPUT_LEN, Kind, Log, Schedule, Span};
use quinn::{congestion::BbrConfig, rustls};
use std::{
    future::Future,
    io,
    net::{SocketAddr, UdpSocket},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};
use tokio::time;
use velark_native::{ChannelConfig, Config, Event, Identity, net::AsyncSocket};

pub type Error = Box<dyn std::error::Error + Send + Sync>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Transport {
    Native,
    Quinn,
    /// The same with its other congestion controller, which takes less notice of loss.
    QuinnBbr,
}
pub const ALL: [Transport; 3] = [Transport::Native, Transport::Quinn, Transport::QuinnBbr];
impl Transport {
    pub fn name(self) -> &'static str {
        match self {
            Transport::Native => "velark-native",
            Transport::Quinn => "Quinn (Cubic)",
            Transport::QuinnBbr => "Quinn (BBR)",
        }
    }
}

/// Bytes asked for as receive buffer, what velark-native asks for by itself.
pub const RECEIVE_BUFFER: usize = 1 << 21;
/// Longest wait for the last button presses.
const DRAIN: Duration = Duration::from_secs(10);

pub struct Job {
    /// Where the client connects: the relay.
    pub to: mpsc::Receiver<SocketAddr>,
    /// Called by the client once connected.
    pub connected: Box<dyn FnOnce() + Send>,
    pub span: Span,
}

fn any() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 0))
}
fn run<T>(task: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(task)
}
/// Servers run until the process ends or the client closes.
fn spawn_server(task: impl Future<Output = Result<(), Error>> + Send + 'static) {
    thread::spawn(move || {
        if let Err(e) = run(task) {
            eprintln!("server ended: {e}");
        }
    });
}

/// A client thread, which returns how late its schedule ran.
type Client = thread::JoinHandle<Result<Vec<Duration>, Error>>;

/// Starts the server, then the client.
pub fn start(kind: Transport, job: Job, log: Arc<Log>) -> Result<(SocketAddr, Client), Error> {
    let (tell, address) = mpsc::channel();
    let handle = match kind {
        Transport::Native => {
            let (me, server) = (Identity::generate()?, Identity::generate()?);
            let (allowed, key) = (me.public(), server.public());
            spawn_server(native_server(server, allowed, tell, log.clone()));
            thread::spawn(move || run(native_client(me, key, job, log)))
        }
        Transport::Quinn | Transport::QuinnBbr => {
            let cert = rcgen::generate_simple_self_signed(["localhost".to_owned()])?;
            let der = cert.cert.der().clone();
            let bbr = kind == Transport::QuinnBbr;
            spawn_server(quinn_server(cert, tell, log.clone()));
            thread::spawn(move || run(quinn_client(der, bbr, job, log)))
        }
    };
    Ok((address.recv()?, handle))
}

/// Positions replace each other and leave first. Then button presses, then video, which
/// is dropped when old. The file gets what is left, and large enough queues to fill the
/// path.
fn channels() -> Vec<ChannelConfig> {
    vec![
        ChannelConfig::latest(Kind::Position as u8)
            .priority(0)
            .max_age(Kind::Position.deadline()),
        ChannelConfig::reliable(Kind::Input as u8).priority(1),
        ChannelConfig::unordered(Kind::Video as u8)
            .priority(2)
            .max_age(Kind::Video.deadline()),
        ChannelConfig::reliable(Kind::File as u8)
            .priority(3)
            .window(1024)
            .queue_bytes(2 << 20),
    ]
}

async fn native_server(
    me: Identity,
    client: velark_native::PublicKey,
    tell: mpsc::Sender<SocketAddr>,
    log: Arc<Log>,
) -> Result<(), Error> {
    let config = Config::new(me, channels()).allow(client);
    let mut socket = AsyncSocket::listen(any(), config).await?;
    tell.send(socket.local_addr()?)?;
    loop {
        socket
            .recv(|e| {
                if let Event::Message {
                    channel, payload, ..
                } = e
                {
                    if channel == Kind::File as u8 {
                        log.file_arrived(payload.len());
                    } else {
                        log.arrived(payload);
                    }
                }
            })
            .await?;
    }
}

async fn native_client(
    me: Identity,
    server: velark_native::PublicKey,
    job: Job,
    log: Arc<Log>,
) -> Result<Vec<Duration>, Error> {
    let config = Config::new(me, channels());
    let (mut socket, id) = AsyncSocket::connect(any(), job.to.recv()?, server, config).await?;
    (job.connected)();
    let length = job.span.to;
    let mut plan = Schedule::new(log.start(job.span), length);
    let part = [Kind::File as u8; CHUNK];
    let mut closed = None;
    loop {
        while let Some((kind, _, m)) = plan.take() {
            socket.send(id, kind as u8, &m).await?;
        }
        if plan.start.elapsed() < length {
            // Keep the file's queue full.
            loop {
                match socket.send(id, Kind::File as u8, &part).await {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(e.into()),
                }
            }
        }
        // After the schedule, wait for the last button presses.
        let next = match plan.next() {
            Some(next) => next,
            None => {
                let (now, over) = (Instant::now(), plan.start + length);
                let heard =
                    now >= over + Duration::from_secs(1) && log.missing(Kind::Input, length) == 0;
                if heard || now >= over + DRAIN {
                    return Ok(plan.late);
                }
                now + Duration::from_millis(100)
            }
        };
        tokio::select! {
            () = time::sleep_until(next.into()) => {}
            r = socket.recv(|e| if let Event::Closed { reason, .. } = e { closed = Some(reason) }) => r?,
        }
        if let Some(reason) = closed {
            return Err(format!("closed: {reason:?}").into());
        }
    }
}

/// The same receive buffer as velark-native asks for.
fn quinn_socket() -> Result<UdpSocket, Error> {
    let socket = UdpSocket::bind(any())?;
    velark_sys::udp::set_receive_buffer(&socket, RECEIVE_BUFFER)?;
    Ok(socket)
}

async fn quinn_server(
    cert: rcgen::CertifiedKey<rcgen::KeyPair>,
    tell: mpsc::Sender<SocketAddr>,
    log: Arc<Log>,
) -> Result<(), Error> {
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
    let config = quinn::ServerConfig::with_single_cert(vec![cert.cert.der().clone()], key.into())?;
    let endpoint = quinn::Endpoint::new(
        Default::default(),
        Some(config),
        quinn_socket()?,
        Arc::new(quinn::TokioRuntime),
    )?;
    tell.send(endpoint.local_addr()?)?;
    let conn = endpoint.accept().await.ok_or("no client")?.await?;
    let datagrams = async {
        loop {
            log.arrived(&conn.read_datagram().await?);
        }
        #[expect(unreachable_code)]
        Ok::<_, Error>(())
    };
    let streams = async {
        loop {
            let stream = conn.accept_uni().await?;
            tokio::spawn(quinn_stream(stream, log.clone()));
        }
        #[expect(unreachable_code)]
        Ok::<_, Error>(())
    };
    // The client closes the connection when it is done.
    let _ = tokio::try_join!(datagrams, streams);
    Ok(())
}
/// The first byte tells what a stream carries: all button presses, one video frame or
/// the file.
async fn quinn_stream(mut stream: quinn::RecvStream, log: Arc<Log>) {
    let mut buf = Vec::new();
    let mut kind = None;
    while let Ok(Some(chunk)) = stream.read_chunk(usize::MAX, true).await {
        kind = kind.or_else(|| Kind::of(&chunk.bytes));
        if kind == Some(Kind::File) {
            log.file_arrived(chunk.bytes.len());
            continue;
        }
        buf.extend_from_slice(&chunk.bytes);
        if kind == Some(Kind::Input) {
            while buf.len() >= INPUT_LEN {
                log.arrived(&buf[..INPUT_LEN]);
                buf.drain(..INPUT_LEN);
            }
        } else if buf.len() >= 7_500 {
            // A frame says its length, so it counts even if the reset for its age comes
            // before the end of the stream.
            let len = u32::from_be_bytes(buf[13..17].try_into().unwrap());
            if buf.len() == len as usize {
                log.arrived(&buf);
                return;
            }
        }
    }
}

/// Positions go in datagrams, of which the send buffer holds only the last few, so that
/// old ones make way. Button presses have a stream of the highest priority, every video
/// frame a stream of its own, reset when it is too old, and the file a stream of the
/// lowest priority.
async fn quinn_client(
    cert: rustls::pki_types::CertificateDer<'static>,
    bbr: bool,
    job: Job,
    log: Arc<Log>,
) -> Result<Vec<Duration>, Error> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert)?;
    let mut config = quinn::ClientConfig::with_root_certificates(roots.into())?;
    let mut transport = quinn::TransportConfig::default();
    transport.datagram_send_buffer_size(200);
    if bbr {
        transport.congestion_controller_factory(Arc::new(BbrConfig::default()));
    }
    config.transport_config(Arc::new(transport));
    let mut endpoint = quinn::Endpoint::new(
        Default::default(),
        None,
        quinn_socket()?,
        Arc::new(quinn::TokioRuntime),
    )?;
    endpoint.set_default_client_config(config);
    let conn = endpoint.connect(job.to.recv()?, "localhost")?.await?;
    let mut inputs = conn.open_uni().await?;
    inputs.set_priority(2)?;
    let mut file = conn.open_uni().await?;
    file.set_priority(0)?;
    (job.connected)();
    let length = job.span.to;
    let mut plan = Schedule::new(log.start(job.span), length);
    let start = plan.start;
    let file = tokio::spawn(async move {
        let part = [Kind::File as u8; CHUNK];
        while start.elapsed() < length {
            file.write_all(&part).await?;
        }
        // Kept open, or what is buffered would still go out and count.
        std::future::pending::<()>().await;
        Ok::<_, quinn::WriteError>(())
    });
    while let Some(next) = plan.next() {
        time::sleep_until(next.into()).await;
        while let Some((kind, due, m)) = plan.take() {
            match kind {
                Kind::Position => conn.send_datagram(m.into())?,
                Kind::Input => inputs.write_all(&m).await?,
                _ => {
                    let conn = conn.clone();
                    tokio::spawn(video_frame(conn, m, due + Kind::Video.deadline()));
                }
            }
        }
    }
    let end = Instant::now() + DRAIN;
    time::sleep(Duration::from_secs(1)).await;
    while log.missing(Kind::Input, length) > 0 && Instant::now() < end {
        time::sleep(Duration::from_millis(100)).await;
    }
    if file.is_finished() {
        return Err("the file stopped".into());
    }
    file.abort();
    conn.close(0u8.into(), b"");
    endpoint.wait_idle().await;
    Ok(plan.late)
}
async fn video_frame(conn: quinn::Connection, frame: Vec<u8>, stale: Instant) {
    let Ok(mut stream) = conn.open_uni().await else {
        return;
    };
    let _ = stream.set_priority(1);
    let delivered = async {
        stream.write_all(&frame).await.ok()?;
        stream.finish().ok()?;
        stream.stopped().await.ok()
    };
    if time::timeout_at(stale.into(), delivered).await.is_err() {
        let _ = stream.reset(0u8.into());
    }
}
