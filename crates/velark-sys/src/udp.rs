//! UDP sockets beyond what the standard library offers: a larger receive buffer, no
//! fragments, and many datagrams per system call.
//!
//! | | Large datagrams | Sends many | Receives many |
//! | --- | --- | --- | --- |
//! | Linux, Android | yes | from Linux 4.18 | yes, joined ones from Linux 5.0 |
//! | Windows | yes | from Windows 10 2004 | no |
//! | macOS, iOS | yes | no | no |
//! | others | no | no | no |
use std::{
    io,
    net::{SocketAddr, UdpSocket},
};

#[cfg(unix)]
use std::os::fd::AsFd as Handle;
#[cfg(windows)]
use std::os::windows::io::AsSocket as Handle;

/// Any UDP socket: of the standard library, of Tokio, or borrowed.
pub trait Socket: Handle {}
impl<T: Handle> Socket for T {}

/// Bind a socket. One on `[::]` takes IPv4 as well, which Windows leaves out unless asked
/// before the socket has an address.
pub fn bind(local: SocketAddr) -> io::Result<UdpSocket> {
    #[cfg(windows)]
    if let SocketAddr::V6(v6) = local
        && v6.ip().is_unspecified()
        && let Ok(socket) = system::bind_both(local)
    {
        return Ok(socket);
    }
    UdpSocket::bind(local)
}

/// Ask for a receive buffer of so many bytes. The system may grant less.
pub fn set_receive_buffer(socket: &impl Socket, bytes: usize) -> io::Result<()> {
    let bytes = i32::try_from(bytes).unwrap_or(i32::MAX);
    system::set(socket, system::SOL_SOCKET, system::SO_RCVBUF, bytes)
}

/// What one received message holds: `len` bytes that make datagrams of `stride` bytes, of
/// which the last may be shorter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Received {
    pub from: SocketAddr,
    pub len: usize,
    pub stride: usize,
}
impl Default for Received {
    fn default() -> Self {
        Self {
            from: SocketAddr::from(([0; 4], 0)),
            len: 0,
            stride: 0,
        }
    }
}

/// What to send to one address: `len` bytes that make datagrams of `size` bytes, of which the
/// last may be shorter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Part {
    pub to: SocketAddr,
    pub len: usize,
    pub size: usize,
}

/// Messages that one call of [`Batch::receive`] or [`Batch::send_all`] takes at most.
pub const MOST_MESSAGES: usize = 16;

/// Set up a socket with this once and use it for that socket only.
#[derive(Debug)]
pub struct Batch(system::Batch);
impl Batch {
    /// From now on the system may join datagrams that arrive. If `receives` is true, only
    /// [`receive`](Self::receive) can tell them apart again.
    pub fn new(socket: &impl Socket) -> Self {
        Self(system::Batch::new(socket))
    }
    /// Datagrams that are too large for the way fail, rather than travel in fragments.
    pub fn whole(&self) -> bool {
        self.0.whole
    }
    /// Datagrams that one call of [`send`](Self::send) takes at most. Falls to 1 if the
    /// network device turns out not to manage more.
    pub fn segments(&self) -> usize {
        self.0.segments()
    }
    /// Whether to use [`receive`](Self::receive) rather than the calls of the socket.
    pub fn receives(&self) -> bool {
        system::RECEIVES
    }
    /// Send `data` as datagrams of `size` bytes, of which the last may be shorter. Fails
    /// with `WouldBlock` if nothing was sent and it is worth trying again.
    pub fn send(
        &self,
        socket: &impl Socket,
        data: &[u8],
        size: usize,
        to: SocketAddr,
    ) -> io::Result<()> {
        if size == 0 || data.len().div_ceil(size) > self.segments() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.0.send(socket, data, size, to)
    }
    /// Whether there is [`send_all`](Self::send_all).
    pub fn sends_all(&self) -> bool {
        system::SENDS_ALL
    }
    /// Send `parts`, which lie in `data` one behind the other, each as [`send`](Self::send)
    /// does. Returns how many of them are done with, which is one at least. One that cannot
    /// be sent counts as lost. Fails with `WouldBlock` if there is no room for the first.
    pub fn send_all(&self, socket: &impl Socket, data: &[u8], parts: &[Part]) -> io::Result<usize> {
        let fits = |p: &Part| p.size > 0 && p.len.div_ceil(p.size) <= self.segments();
        let first = parts.first().filter(|_| parts.iter().all(fits));
        let len = parts.iter().map(|p| p.len).sum();
        let (Some(first), Some(data)) = (first, data.get(..len)) else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        match self.0.send_all(socket, data, parts) {
            Ok(n) if n > 0 => return Ok(n),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Err(e),
            _ => {}
        }
        // The first has failed. It must not hold up the others, and may still pass uncut.
        match self
            .0
            .send(socket, &data[..first.len], first.size, first.to)
        {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Err(e),
            _ => Ok(1),
        }
    }
    /// Receive one message into each `each` bytes of `buffer`, as long as there is one, and
    /// return how many. With `each` below 64 KiB joined datagrams can be cut off. Fails with
    /// `WouldBlock` if there is none and the socket does not block.
    pub fn receive(
        &self,
        socket: &impl Socket,
        buffer: &mut [u8],
        each: usize,
        got: &mut [Received],
    ) -> io::Result<usize> {
        if each == 0 || buffer.len() < each || got.is_empty() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.0.receive(socket, buffer, each, got)
    }
}

/// A control message as the system lays it out, with a value of at most 8 bytes.
#[cfg(any(target_os = "linux", target_os = "android", windows))]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Control<T> {
    len: usize,
    level: i32,
    kind: i32,
    value: T,
}
#[cfg(any(target_os = "linux", target_os = "android", windows))]
impl<T> Control<T> {
    /// Without the padding behind the value.
    const LEN: usize = std::mem::offset_of!(Self, value) + size_of::<T>();
    fn new(level: i32, kind: i32, value: T) -> Self {
        Self {
            len: Self::LEN,
            level,
            kind,
            value,
        }
    }
}

/// `sockaddr_in` or `sockaddr_in6`, which these systems lay out alike.
#[cfg(any(target_os = "linux", target_os = "android", windows))]
#[repr(C, align(8))]
#[derive(Clone, Copy, Default)]
struct Address([u8; 28]);
#[cfg(any(target_os = "linux", target_os = "android", windows))]
impl Address {
    const INET: u16 = 2;
    const INET6: u16 = if cfg!(windows) { 23 } else { 10 };

    fn new(address: SocketAddr) -> (Self, usize) {
        let mut a = [0; 28];
        a[2..4].copy_from_slice(&address.port().to_be_bytes());
        match address {
            SocketAddr::V4(v4) => {
                a[..2].copy_from_slice(&Self::INET.to_ne_bytes());
                a[4..8].copy_from_slice(&v4.ip().octets());
                (Self(a), 16)
            }
            SocketAddr::V6(v6) => {
                a[..2].copy_from_slice(&Self::INET6.to_ne_bytes());
                a[4..8].copy_from_slice(&v6.flowinfo().to_ne_bytes());
                a[8..24].copy_from_slice(&v6.ip().octets());
                a[24..].copy_from_slice(&v6.scope_id().to_ne_bytes());
                (Self(a), 28)
            }
        }
    }
    #[cfg(any(test, not(windows)))]
    fn read(&self) -> Option<SocketAddr> {
        use std::net::SocketAddrV6;
        fn at<const N: usize>(a: &[u8; 28], i: usize) -> [u8; N] {
            std::array::from_fn(|k| a[i + k])
        }
        let a = &self.0;
        let port = u16::from_be_bytes(at(a, 2));
        match u16::from_ne_bytes(at(a, 0)) {
            Self::INET => Some(SocketAddr::from((at::<4>(a, 4), port))),
            Self::INET6 => {
                let (flow, scope) = (u32::from_ne_bytes(at(a, 4)), u32::from_ne_bytes(at(a, 24)));
                Some(SocketAddrV6::new(at::<16>(a, 8).into(), port, flow, scope).into())
            }
            _ => None,
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[path = "udp/linux.rs"]
mod system;
#[cfg(windows)]
#[path = "udp/windows.rs"]
mod system;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
#[path = "udp/unix.rs"]
mod system;

#[cfg(unix)]
fn set_option(
    socket: &impl std::os::fd::AsFd,
    level: i32,
    name: i32,
    value: i32,
) -> io::Result<()> {
    use std::{ffi::c_void, os::fd::AsRawFd};
    unsafe extern "C" {
        fn setsockopt(fd: i32, level: i32, name: i32, value: *const c_void, len: u32) -> i32;
    }
    let fd = socket.as_fd().as_raw_fd();
    let len = size_of::<i32>() as u32;
    // SAFETY: the descriptor is open while it is borrowed, and the system only reads `len`
    // bytes from `value`, which outlives the call.
    match unsafe { setsockopt(fd, level, name, (&raw const value).cast(), len) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(test)]
mod tests;
