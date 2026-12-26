//! macOS and iOS, which only learn not to fragment, and systems of which we know nothing.
use super::{Part, Received, Socket};
use std::{io, net::SocketAddr};

pub(super) use super::set_option as set;
pub const SOL_SOCKET: i32 = 0xffff;
pub const SO_RCVBUF: i32 = 0x1002;
pub const RECEIVES: bool = false;
pub const SENDS_ALL: bool = false;

#[derive(Debug)]
pub struct Batch {
    pub whole: bool,
}
impl Batch {
    pub fn new(socket: &impl Socket) -> Self {
        Self {
            whole: cfg!(target_vendor = "apple") && keep_whole(socket),
        }
    }
    pub fn segments(&self) -> usize {
        1
    }
    pub fn send(&self, _: &impl Socket, _: &[u8], _: usize, _: SocketAddr) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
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

/// The option of the family that the socket has not is refused.
fn keep_whole(socket: &impl Socket) -> bool {
    const IPPROTO_IP: i32 = 0;
    const IP_DONTFRAG: i32 = 28;
    const IPPROTO_IPV6: i32 = 41;
    const IPV6_DONTFRAG: i32 = 62;
    set(socket, IPPROTO_IP, IP_DONTFRAG, 1).is_ok()
        || set(socket, IPPROTO_IPV6, IPV6_DONTFRAG, 1).is_ok()
}
