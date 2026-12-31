//! One end of a connection over a line of the Linux kernel, for velark-native, TCP with TLS 1.3,
//! Quinn, ENet, KCP and bare UDP. `tests/lines.sh` puts the two ends into networks of their own,
//! makes the line between them slow or lossy, and starts everything.
//!
//! `lines server|client TRANSPORT PROGRAM SECONDS DIRECTORY` is one end. Both write what they saw
//! into the directory. `lines check DIRECTORY` fails if the machine disturbed that run.
//! `lines report DIRECTORY` makes tables from all runs below it.
mod datagram;
mod load;
mod quic;
mod report;
mod tcp;

use load::{Kind, Log, Program, SETUP_EVERY, Sender, Start, clock, message};
use std::{
    future::Future,
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    task::JoinSet,
    time::{sleep, sleep_until},
};

pub type Error = Box<dyn std::error::Error + Send + Sync>;

pub const ANY: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
/// Of the server, in the network that the script makes. `LINES_SERVER` replaces it.
const SERVER: &str = "10.9.3.2:7000";

/// What one end has to do.
#[derive(Clone)]
pub struct Task {
    pub address: SocketAddr,
    pub program: Program,
    pub length: Duration,
    /// Time for the last repairs. What needs longer counts as lost.
    pub drain: Duration,
    pub dir: PathBuf,
}
impl Task {
    /// The server listens. The client may need this, its certificate.
    pub fn ready(&self, cert: &[u8]) -> std::io::Result<()> {
        // Renamed when complete, or the client could read half of it.
        std::fs::write(self.dir.join("cert"), cert)?;
        std::fs::rename(self.dir.join("cert"), self.dir.join("ready"))
    }
    pub async fn wait_ready(&self) -> Result<Vec<u8>, Error> {
        for _ in 0..500 {
            if let Ok(cert) = std::fs::read(self.dir.join("ready")) {
                return Ok(cert);
            }
            sleep(Duration::from_millis(10)).await;
        }
        Err("no server".into())
    }
    /// The script says when the client is done.
    async fn done(&self) {
        while !self.dir.join("done").exists() {
            sleep(Duration::from_millis(50)).await;
        }
    }
}

/// For the program `setup`: a message that is due now.
pub fn first_message(number: u32) -> Vec<u8> {
    message(Kind::Event, number, clock())
}
/// Open connections one after the other, whatever became of the earlier ones. Each gets its
/// number and the message to send, whose age counts from here.
pub async fn connect_often<F>(
    task: &Task,
    open: impl Fn(Task, u32, Vec<u8>) -> F,
) -> Result<(), Error>
where
    F: Future<Output = Result<(), Error>> + Send + 'static,
{
    let start = Start::now(task.length);
    let sender = Sender::new(&task.dir, start)?;
    let mut running = JoinSet::new();
    let mut n = 0;
    while SETUP_EVERY * n < task.length {
        sleep_until((start.at + SETUP_EVERY * n).into()).await;
        let one = open(task.clone(), n, first_message(n));
        running.spawn(async move {
            if let Err(e) = one.await {
                eprintln!("a connection failed: {e}");
            }
        });
        n += 1;
    }
    sleep(task.drain).await;
    Ok(sender.finish()?)
}

async fn server(task: &Task, transport: &str) -> Result<(), Error> {
    let log = Arc::new(Mutex::new(Log::default()));
    let run = async {
        let log = log.clone();
        match transport {
            "udp" => datagram::udp_server(task, log).await,
            "velark" | "velark-early" => datagram::native_server(task, log).await,
            "enet" | "enet-reliable" => datagram::enet_server(task, log).await,
            "kcp" | "kcp-told" => datagram::kcp_server(task, log).await,
            _ => match quic_mode(transport) {
                Some(mode) => quic::server(task, mode, log).await,
                None => tcp::server(task, log).await,
            },
        }
    };
    tokio::select! {
        r = run => r?,
        () = task.done() => {}
    }
    let log = std::mem::take(&mut *log.lock().unwrap());
    Ok(log.write(&task.dir)?)
}
fn quic_mode(transport: &str) -> Option<quic::Mode> {
    let (streams, bbr) = match transport {
        "quinn-datagrams" => (false, false),
        "quinn" | "quinn-early" => (true, false),
        "quinn-bbr" => (true, true),
        _ => return None,
    };
    Some(quic::Mode { streams, bbr })
}

async fn client(task: &Task, transport: &str) -> Result<(), Error> {
    if task.program == Program::Setup {
        return match transport {
            "velark" | "velark-early" => {
                datagram::native_setup(task, transport.ends_with("early")).await
            }
            "tcp-one" | "tcp-early" => tcp::setup(task, transport.ends_with("early")).await,
            "quinn" | "quinn-early" => quic::setup(task, transport.ends_with("early")).await,
            "enet" => datagram::enet_setup(task).await,
            _ => Err(format!("{transport} has no setup to measure").into()),
        };
    }
    match transport {
        "udp" => datagram::udp_client(task).await,
        "velark" => datagram::native_client(task).await,
        // The kernel's congestion control is the script's business.
        "tcp-one" | "tcp-one-bbr" => tcp::client(task, true).await,
        "tcp-each" | "tcp-each-bbr" => tcp::client(task, false).await,
        "enet" => datagram::enet_client(task, false).await,
        "enet-reliable" => datagram::enet_client(task, true).await,
        "kcp" | "kcp-told" => datagram::kcp_client(task, transport.ends_with("told")).await,
        _ => match quic_mode(transport) {
            Some(mode) => quic::client(task, mode).await,
            None => Err(format!("no transport {transport}").into()),
        },
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Error> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (end, transport, program, seconds, dir) = match args[..] {
        ["check", dir] => return report::check(dir.as_ref()),
        ["report", dir] => return report::print(dir.as_ref()),
        [
            end @ ("server" | "client"),
            transport,
            program,
            seconds,
            dir,
        ] => (end, transport, Program::parse(program)?, seconds, dir),
        _ => return Err("lines server|client|check|report, see the source".into()),
    };
    let task = Task {
        address: std::env::var("LINES_SERVER")
            .as_deref()
            .unwrap_or(SERVER)
            .parse()?,
        program,
        length: Duration::from_secs(seconds.parse()?),
        drain: match program {
            Program::Bulk => Duration::from_millis(500),
            _ => Duration::from_secs(5),
        },
        dir: dir.into(),
    };
    if end == "server" {
        server(&task, transport).await
    } else {
        client(&task, transport).await
    }
}

// It reads the processor time from /proc.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// An address that TCP and UDP can both use, another one for each run. Its port is below those
    /// that Linux hands out by itself, or somebody else could get it before the server does.
    fn free(run: u16) -> SocketAddr {
        let first = 20_000 + (std::process::id() % 256) as u16 * 32 + run;
        (first..32_000)
            .map(|port| SocketAddr::from(([127, 0, 0, 1], port)))
            .find(|at| {
                std::net::TcpListener::bind(at).is_ok() && std::net::UdpSocket::bind(at).is_ok()
            })
            .unwrap()
    }

    /// Judged by what arrives, not by time, so a busy machine does not matter.
    #[tokio::test]
    async fn every_transport_carries_its_programs() {
        let root = std::env::temp_dir().join(format!("velark-lines-{}", std::process::id()));
        let both = [
            "velark",
            "tcp-one",
            "tcp-each",
            "quinn",
            "quinn-datagrams",
            "quinn-bbr",
            "enet",
            "enet-reliable",
            "kcp",
        ];
        let setup = [
            "velark",
            "velark-early",
            "tcp-one",
            "tcp-early",
            "quinn",
            "quinn-early",
            "enet",
        ];
        let runs = [("udp", Program::Game)]
            .into_iter()
            .chain(both.map(|t| (t, Program::Both)))
            .chain(setup.map(|t| (t, Program::Setup)));
        for (n, (transport, program)) in runs.enumerate() {
            let dir = root.join(n.to_string());
            std::fs::create_dir_all(&dir).unwrap();
            let task = Task {
                address: free(n as u16),
                program,
                length: Duration::from_secs(1),
                drain: Duration::from_secs(1),
                dir: dir.clone(),
            };
            let name = format!("{transport}, {program:?}");
            let sending = async {
                let sent = client(&task, transport).await;
                std::fs::write(dir.join("done"), "").unwrap();
                sent
            };
            let (served, sent) = tokio::join!(server(&task, transport), sending);
            assert!(
                served.is_ok() && sent.is_ok(),
                "{name}: {served:?} {sent:?}"
            );
            let got = std::fs::read_to_string(dir.join("server")).unwrap();
            let count = |start: &str| got.lines().filter(|l| l.starts_with(start)).count();
            let expected = if program == Program::Setup { 10 } else { 20 };
            assert_eq!(count("m 3 "), expected, "{transport}: button presses");
            if program != Program::Setup {
                assert!(count("m 1 ") > 40, "{transport}: positions");
                assert!(count("m 2 ") > 40, "{transport}: voice");
            }
            assert_eq!(
                count("f ") > 0,
                program == Program::Both,
                "{transport}: file"
            );
            assert!(dir.join("client").exists());
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
