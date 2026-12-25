//! Waiting on Windows: millisecond timers, and for datagrams without losing any.
//!
//! Windows wakes sleeping threads on a tick of 15.6 ms unless a process asks for a finer
//! one. Timers of a few milliseconds then fire up to three times too late. A receive that
//! times out there can also take a datagram with it, see [`wait_readable`]. This crate
//! holds the only unsafe code of the workspace, so that the others can forbid it.

use std::{io, net::UdpSocket, time::Duration};

/// Asks for a tick of one millisecond until dropped. Does nothing on other systems.
///
/// Windows counts the requests of a process, so guards may overlap.
#[derive(Debug)]
#[must_use = "the request ends when this is dropped"]
pub struct FineTimer {
    granted: bool,
}

impl FineTimer {
    pub fn request() -> Self {
        Self {
            granted: system::begin(),
        }
    }
    /// Whether the system accepted the request, or needs none.
    pub fn granted(&self) -> bool {
        self.granted
    }
}
impl Drop for FineTimer {
    fn drop(&mut self) {
        // Every accepted request has to be matched by exactly one release.
        if self.granted {
            system::end();
        }
    }
}

/// Wait until `socket` has something to read, for at most this long in whole milliseconds,
/// but at least one. Returns at once on other systems. `Ok` does not say that there is
/// something: the time may have run out, so expect `WouldBlock` from the read.
///
/// Use it with a nonblocking socket in place of a read timeout. On Windows a receive that
/// times out just as a datagram arrives can lose it, or fail with `WSA_IO_PENDING`.
pub fn wait_readable(socket: &UdpSocket, most: Duration) -> io::Result<()> {
    let ms = most.as_millis().clamp(1, i32::MAX as u128);
    system::wait_readable(socket, ms as i32)
}

#[cfg(windows)]
mod system {
    use std::{io, net::UdpSocket, os::windows::io::AsRawSocket};

    /// `WSAPOLLFD`
    #[repr(C)]
    struct PollFd {
        socket: usize,
        events: i16,
        returned: i16,
    }
    const POLLRDNORM: i16 = 0x100;
    const SOCKET_ERROR: i32 = -1;

    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn WSAPoll(sockets: *mut PollFd, count: u32, milliseconds: i32) -> i32;
    }
    #[link(name = "winmm")]
    unsafe extern "system" {
        fn timeBeginPeriod(milliseconds: u32) -> u32;
        fn timeEndPeriod(milliseconds: u32) -> u32;
    }
    const PERIOD: u32 = 1;
    const NO_ERROR: u32 = 0;

    pub fn begin() -> bool {
        // SAFETY: takes a plain integer and may be called from any thread.
        unsafe { timeBeginPeriod(PERIOD) == NO_ERROR }
    }
    pub fn end() {
        // SAFETY: as above, and `FineTimer` calls it once per accepted request.
        unsafe { timeEndPeriod(PERIOD) };
    }
    pub fn wait_readable(socket: &UdpSocket, milliseconds: i32) -> io::Result<()> {
        let mut one = PollFd {
            socket: socket.as_raw_socket() as usize,
            events: POLLRDNORM,
            returned: 0,
        };
        // SAFETY: points to one element that outlives the call, and the borrow keeps the
        // socket open.
        match unsafe { WSAPoll(&mut one, 1, milliseconds) } {
            SOCKET_ERROR => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    }
}
#[cfg(not(windows))]
mod system {
    pub fn begin() -> bool {
        true
    }
    pub fn end() {}
    pub fn wait_readable(_: &std::net::UdpSocket, _: i32) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_overlap() {
        let first = FineTimer::request();
        let second = FineTimer::request();
        assert!(first.granted() && second.granted());
        drop(first);
        assert!(second.granted());
    }

    #[cfg(windows)]
    #[test]
    fn waits_for_a_datagram_and_no_longer() {
        use std::time::Instant;
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let start = Instant::now();
        wait_readable(&socket, Duration::from_millis(50)).unwrap();
        assert!(start.elapsed() >= Duration::from_millis(45));
        socket.send_to(b"x", socket.local_addr().unwrap()).unwrap();
        let start = Instant::now();
        wait_readable(&socket, Duration::from_secs(20)).unwrap();
        assert!(start.elapsed() < Duration::from_secs(10));
    }
}
