//! Windows: `WSASendMsg` with segments. It can join datagrams that arrive too, but that has
//! been seen to go wrong (quinn-rs/quinn#2041), so they come one at a time.
use super::{Address, Control, Part, Received, Socket};
use std::{
    ffi::c_void,
    io,
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    os::windows::io::{AsRawSocket, FromRawSocket},
    ptr::null_mut,
};

pub const SOL_SOCKET: i32 = 0xffff;
pub const SO_RCVBUF: i32 = 0x1002;
pub const RECEIVES: bool = false;
pub const SENDS_ALL: bool = false;

const IPPROTO_IP: i32 = 0;
const IP_DONTFRAGMENT: i32 = 14;
const IPPROTO_IPV6: i32 = 41;
const IPV6_DONTFRAG: i32 = 14;
const IPV6_V6ONLY: i32 = 27;
const AF_INET6: i32 = 23;
const SOCK_DGRAM: i32 = 2;
/// As the standard library opens its sockets: overlapped, and not for child processes.
const FLAGS: u32 = 0x01 | 0x80;
const IPPROTO_UDP: i32 = 17;
const UDP_SEND_MSG_SIZE: i32 = 2;

#[repr(C)]
struct Slice {
    len: u32,
    base: *mut c_void,
}
#[repr(C)]
struct Message {
    name: *mut c_void,
    name_len: i32,
    data: *mut Slice,
    data_len: u32,
    control: Slice,
    flags: u32,
}
#[link(name = "ws2_32")]
unsafe extern "system" {
    fn setsockopt(socket: usize, level: i32, name: i32, value: *const c_void, len: i32) -> i32;
    fn WSASocketW(
        family: i32,
        kind: i32,
        protocol: i32,
        info: *const c_void,
        group: u32,
        flags: u32,
    ) -> usize;
    fn bind(socket: usize, name: *const c_void, len: i32) -> i32;
    fn WSASendMsg(
        socket: usize,
        message: *const Message,
        flags: u32,
        sent: *mut u32,
        overlapped: *mut c_void,
        done: *const c_void,
    ) -> i32;
}

pub fn set(socket: &impl Socket, level: i32, name: i32, value: i32) -> io::Result<()> {
    let handle = socket.as_socket().as_raw_socket() as usize;
    let len = size_of::<i32>() as i32;
    // SAFETY: the socket is open while it is borrowed, and the system only reads `len` bytes
    // from `value`, which outlives the call.
    match unsafe { setsockopt(handle, level, name, (&raw const value).cast(), len) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Bind a socket for IPv6 that takes IPv4 as well.
pub fn bind_both(local: SocketAddr) -> io::Result<UdpSocket> {
    // The first socket of the standard library starts up the network of the process.
    drop(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)));
    // SAFETY: no pointer is passed but null, which asks for the usual provider.
    let handle = unsafe { WSASocketW(AF_INET6, SOCK_DGRAM, IPPROTO_UDP, null_mut(), 0, FLAGS) };
    if handle == usize::MAX {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the socket was just opened and nobody else owns it.
    let socket = unsafe { UdpSocket::from_raw_socket(handle as u64) };
    set(&socket, IPPROTO_IPV6, IPV6_V6ONLY, 0)?;
    let (name, len) = Address::new(local);
    // SAFETY: the socket is open, and the system only reads `len` bytes from `name`, which
    // outlives the call.
    match unsafe { bind(handle, (&raw const name).cast(), len as i32) } {
        0 => Ok(socket),
        _ => Err(io::Error::last_os_error()),
    }
}

#[derive(Debug)]
pub struct Batch {
    pub whole: bool,
    segments: usize,
}
impl Batch {
    pub fn new(socket: &impl Socket) -> Self {
        let v4 = set(socket, IPPROTO_IP, IP_DONTFRAGMENT, 1).is_ok();
        let v6 = set(socket, IPPROTO_IPV6, IPV6_DONTFRAG, 1).is_ok();
        Self {
            // The option of the family that the socket has not is refused.
            whole: v4 || v6,
            segments: if cuts() { 512 } else { 1 },
        }
    }
    pub fn segments(&self) -> usize {
        self.segments
    }
    pub fn send(
        &self,
        socket: &impl Socket,
        data: &[u8],
        size: usize,
        to: SocketAddr,
    ) -> io::Result<()> {
        let error = |_| io::Error::from(io::ErrorKind::InvalidInput);
        let (mut name, name_len) = Address::new(to);
        let mut slice = Slice {
            len: u32::try_from(data.len()).map_err(error)?,
            base: data.as_ptr().cast_mut().cast(),
        };
        let size = u32::try_from(size).map_err(error)?;
        let mut control = Control::new(IPPROTO_UDP, UDP_SEND_MSG_SIZE, size);
        let message = Message {
            name: (&raw mut name).cast(),
            name_len: name_len as i32,
            data: &raw mut slice,
            data_len: 1,
            control: Slice {
                len: size_of_val(&control) as u32,
                base: (&raw mut control).cast(),
            },
            flags: 0,
        };
        let handle = socket.as_socket().as_raw_socket() as usize;
        let (mut sent, none) = (0, null_mut());
        // SAFETY: the socket is open while it is borrowed. `message` and all it points to
        // outlive the call, with the right lengths, and the system only reads them. Without
        // `overlapped` the call is over when it returns.
        let failed =
            unsafe { WSASendMsg(handle, &raw const message, 0, &raw mut sent, none, none) };
        match failed {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }
    pub fn send_all(&self, _: &impl Socket, _: &[u8], _: &[Part]) -> io::Result<usize> {
        Err(io::ErrorKind::Unsupported.into())
    }
    pub fn receive(
        &self,
        _: &impl Socket,
        _: &mut [u8],
        _: usize,
        _: &mut [Received],
    ) -> io::Result<usize> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// Whether the system cuts messages into datagrams.
fn cuts() -> bool {
    let any = UdpSocket::bind("[::]:0").or_else(|_| UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)));
    any.is_ok_and(|socket| set(&socket, IPPROTO_UDP, UDP_SEND_MSG_SIZE, 1500).is_ok())
}
