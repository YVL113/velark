//! The default gateway. The standard library cannot tell, so the system is asked: a file on
//! Linux, its `route` program elsewhere. The numbers are read, never the translated words.
use crate::Net;
use std::{
    io::Read,
    net::{IpAddr, Ipv4Addr, SocketAddrV4, UdpSocket},
    process::{Command, Stdio},
    time::Duration,
};
use tokio::{sync::oneshot, time::timeout};

/// More text than any routing table we care about.
const MAX: u64 = 64 * 1024;
const WAIT: Duration = Duration::from_secs(2);

/// Best first. Empty if the system would not say.
pub async fn default_gateways() -> Vec<Ipv4Addr> {
    let mut found = if cfg!(any(target_os = "linux", target_os = "android")) {
        let mut text = String::new();
        let file = std::fs::File::open("/proc/net/route");
        let read = file.and_then(|f| f.take(MAX).read_to_string(&mut text));
        read.map_or(vec![], |_| from_proc(&text))
    } else if cfg!(windows) {
        // By its full path, so that no other `route` can take its place.
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let route = format!(r"{root}\System32\route.exe");
        run(&route, &["print", "-4", "0.0.0.0"])
            .await
            .map_or(vec![], |t| from_windows(&t))
    } else {
        run("/sbin/route", &["-n", "get", "default"])
            .await
            .map_or(vec![], |t| from_bsd(&t))
    };
    found.truncate(2);
    found
}

/// What a program prints, or nothing if it takes too long.
async fn run(program: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let out = child.stdout.take()?;
    let (done, read) = oneshot::channel();
    std::thread::spawn(move || {
        let mut bytes = vec![];
        let _ = out.take(MAX).read_to_end(&mut bytes);
        let _ = done.send(String::from_utf8_lossy(&bytes).into_owned());
    });
    let text = timeout(WAIT, read).await;
    // Both fail harmlessly if it has ended.
    let _ = child.kill();
    let _ = child.wait();
    text.ok()?.ok()
}

/// `route print`: destination, mask, gateway, interface and metric of each active route.
pub fn from_windows(text: &str) -> Vec<Ipv4Addr> {
    let mut found: Vec<(u32, Ipv4Addr)> = text
        .lines()
        .filter_map(
            |line| match line.split_whitespace().collect::<Vec<_>>()[..] {
                ["0.0.0.0", "0.0.0.0", gateway, _, metric] => {
                    Some((metric.parse().ok()?, gateway.parse().ok()?))
                }
                _ => None,
            },
        )
        .collect();
    found.sort_by_key(|(metric, _)| *metric);
    found.into_iter().map(|(_, gateway)| gateway).collect()
}

/// `/proc/net/route`, with addresses as hex numbers in the order of the machine.
pub fn from_proc(text: &str) -> Vec<Ipv4Addr> {
    let hex = |s: &str| u32::from_str_radix(s, 16).ok();
    let mut found: Vec<(u32, Ipv4Addr)> = text
        .lines()
        .filter_map(|line| {
            let f: Vec<_> = line.split_whitespace().collect();
            let default = f.len() > 7 && hex(f[1])? == 0 && hex(f[7])? == 0;
            // 2 marks a route through a gateway.
            if !default || hex(f[3])? & 2 == 0 {
                return None;
            }
            Some((f[6].parse().ok()?, Ipv4Addr::from(hex(f[2])?.to_ne_bytes())))
        })
        .collect();
    found.sort_by_key(|(metric, _)| *metric);
    found.into_iter().map(|(_, gateway)| gateway).collect()
}

/// `route -n get default` of macOS and the BSDs.
pub fn from_bsd(text: &str) -> Vec<Ipv4Addr> {
    text.lines()
        .filter_map(|line| line.trim().strip_prefix("gateway:")?.trim().parse().ok())
        .collect()
}

/// The address of this computer on the way to `to`. Sends nothing.
pub fn address_towards(to: Ipv4Addr) -> Option<Ipv4Addr> {
    let bind = if to.is_loopback() {
        Ipv4Addr::LOCALHOST
    } else {
        Ipv4Addr::UNSPECIFIED
    };
    let socket = UdpSocket::bind((bind, 0)).ok()?;
    socket.connect((to, 9)).ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

/// Where routers usually are, for when the system would not say.
pub fn guesses(net: &Net) -> Vec<SocketAddrV4> {
    // An address for documentation, only to see which way packets would leave.
    let Some(own) = address_towards(Ipv4Addr::new(192, 0, 2, 1)) else {
        return vec![];
    };
    let [a, b, c, d] = own.octets();
    [1, 254]
        .into_iter()
        .filter(|last| *last != d && net.is_local(own))
        .map(|last| SocketAddrV4::new(Ipv4Addr::new(a, b, c, last), crate::pmp::PORT))
        .collect()
}
