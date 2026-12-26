//! Linux and Android: `sendmsg` with segments, and `recvmmsg` with joined datagrams.
use super::{Address, Control, MOST_MESSAGES, Part, Received, Socket};
use std::{
    ffi::c_void,
    io::{self, ErrorKind},
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    os::fd::AsRawFd,
    ptr::null_mut,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};

pub(super) use super::set_option as set;

/// These two architectures number them differently.
const OLD: bool = cfg!(any(
    target_arch = "mips",
    target_arch = "mips64",
    target_arch = "mips32r6",
    target_arch = "mips64r6",
    target_arch = "sparc",
    target_arch = "sparc64"
));
pub const SOL_SOCKET: i32 = if OLD { 0xffff } else { 1 };
pub const SO_RCVBUF: i32 = if OLD { 0x1002 } else { 8 };
pub const RECEIVES: bool = true;
pub const SENDS_ALL: bool = true;

const IPPROTO_IP: i32 = 0;
const IP_MTU_DISCOVER: i32 = 10;
const IPPROTO_IPV6: i32 = 41;
const IPV6_MTU_DISCOVER: i32 = 23;
const IPV6_DONTFRAG: i32 = 62;
/// Never fragment, and do not trust what the system believes about the way.
const PROBE: i32 = 3;
const SOL_UDP: i32 = 17;
const UDP_SEGMENT: i32 = 103;
const UDP_GRO: i32 = 104;
/// Wait for the first message only, if the socket blocks at all.
const MSG_WAITFORONE: i32 = 0x10000;
const EIO: i32 = 5;
const EINVAL: i32 = 22;

/// The layouts of the kernel, which every C library here shares.
#[repr(C)]
struct Slice {
    base: *mut c_void,
    len: usize,
}
#[repr(C)]
struct Message {
    name: *mut c_void,
    name_len: u32,
    data: *mut Slice,
    data_len: usize,
    control: *mut c_void,
    control_len: usize,
    flags: i32,
}
#[repr(C)]
struct Counted {
    message: Message,
    len: u32,
}
const NO_SLICE: Slice = Slice {
    base: null_mut(),
    len: 0,
};
const NO_MESSAGE: Counted = Counted {
    message: Message {
        name: null_mut(),
        name_len: 0,
        data: null_mut(),
        data_len: 0,
        control: null_mut(),
        control_len: 0,
        flags: 0,
    },
    len: 0,
};
unsafe extern "C" {
    fn sendmsg(fd: i32, message: *const Message, flags: i32) -> isize;
    fn recvmmsg(fd: i32, all: *mut Counted, n: u32, flags: i32, timeout: *mut c_void) -> i32;
    fn sendmmsg(fd: i32, all: *mut Counted, n: u32, flags: i32) -> i32;
}

/// Repeat a call that a signal interrupted.
fn uninterrupted(mut call: impl FnMut() -> isize) -> io::Result<usize> {
    loop {
        if let Ok(n) = usize::try_from(call()) {
            return Ok(n);
        }
        let e = io::Error::last_os_error();
        if e.kind() != ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// Send one message, cut into datagrams of `segment` bytes if there is one.
fn send(
    socket: &impl Socket,
    data: &[u8],
    to: &mut (Address, usize),
    segment: Option<u16>,
) -> io::Result<()> {
    let mut slice = Slice {
        base: data.as_ptr().cast_mut().cast(),
        len: data.len(),
    };
    let mut control = segment.map(|s| Control::new(SOL_UDP, UDP_SEGMENT, s));
    let message = Message {
        name: (&raw mut to.0).cast(),
        name_len: to.1 as u32,
        data: &raw mut slice,
        data_len: 1,
        control: control
            .as_mut()
            .map_or(null_mut(), |c| (&raw mut *c).cast()),
        control_len: control.as_ref().map_or(0, size_of_val),
        flags: 0,
    };
    let fd = socket.as_fd().as_raw_fd();
    // SAFETY: the descriptor is open while it is borrowed. `message` and all it points to
    // outlive the call, with the right lengths, and the system only reads them.
    uninterrupted(|| unsafe { sendmsg(fd, &raw const message, 0) }).map(|_| ())
}

#[derive(Debug)]
pub struct Batch {
    pub whole: bool,
    segments: AtomicUsize,
}
impl Batch {
    pub fn new(socket: &impl Socket) -> Self {
        // Old systems do not join, which does no harm.
        let _ = set(socket, SOL_UDP, UDP_GRO, 1);
        // A socket for IPv6 may also carry IPv4. One for IPv4 refuses the options of IPv6.
        let v4 = set(socket, IPPROTO_IP, IP_MTU_DISCOVER, PROBE).is_ok();
        let v6 = set(socket, IPPROTO_IPV6, IPV6_MTU_DISCOVER, PROBE);
        let v6 = match v6 {
            Ok(()) => set(socket, IPPROTO_IPV6, IPV6_DONTFRAG, 1).is_ok(),
            Err(_) => is_v4(socket),
        };
        Self {
            whole: v4 && v6,
            segments: AtomicUsize::new(if cuts() { 64 } else { 1 }),
        }
    }
    pub fn segments(&self) -> usize {
        self.segments.load(Relaxed)
    }
    pub fn send(
        &self,
        socket: &impl Socket,
        data: &[u8],
        size: usize,
        to: SocketAddr,
    ) -> io::Result<()> {
        let mut to = Address::new(to);
        // Some devices dislike being told to cut what is only one datagram.
        let segment = u16::try_from(size).ok().filter(|_| size < data.len());
        let Some(segment) = segment else {
            return send(socket, data, &mut to, None);
        };
        let Err(e) = send(socket, data, &mut to, Some(segment)) else {
            return Ok(());
        };
        if !matches!(e.raw_os_error(), Some(EIO | EINVAL)) {
            return Err(e);
        }
        // Either the device cannot cut, or each of the datagrams is too large for it. Sent
        // one by one they get through in the first case, which tells the two apart.
        for (i, one) in data.chunks(size).enumerate() {
            match send(socket, one, &mut to, None) {
                Ok(()) => self.segments.store(1, Relaxed),
                // The rest counts as lost, for the first have gone.
                Err(e) if e.kind() == ErrorKind::WouldBlock && i > 0 => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
    pub fn send_all(
        &self,
        socket: &impl Socket,
        mut data: &[u8],
        parts: &[Part],
    ) -> io::Result<usize> {
        let mut names = [Address::default(); MOST_MESSAGES];
        let mut controls = [Control::<u16>::default(); MOST_MESSAGES];
        let mut slices = [NO_SLICE; MOST_MESSAGES];
        let mut messages = [NO_MESSAGE; MOST_MESSAGES];
        let rows = names.iter_mut().zip(&mut controls);
        let rows = rows.zip(&mut slices).zip(&mut messages);
        for (part, (((name, control), slice), m)) in parts.iter().zip(rows) {
            let (one, rest) = data.split_at(part.len);
            data = rest;
            let name_len;
            (*name, name_len) = Address::new(part.to);
            *slice = Slice {
                base: one.as_ptr().cast_mut().cast(),
                len: one.len(),
            };
            m.message.name = (&raw mut *name).cast();
            m.message.name_len = name_len as u32;
            m.message.data = &raw mut *slice;
            m.message.data_len = 1;
            // Some devices dislike being told to cut what is only one datagram.
            if let Ok(size) = u16::try_from(part.size)
                && part.size < part.len
            {
                *control = Control::new(SOL_UDP, UDP_SEGMENT, size);
                m.message.control = (&raw mut *control).cast();
                m.message.control_len = size_of::<Control<u16>>();
            }
        }
        let fd = socket.as_fd().as_raw_fd();
        let n = parts.len().min(MOST_MESSAGES) as u32;
        // SAFETY: the descriptor is open while it is borrowed. The first `n` messages and all
        // they point to outlive the call, with the right lengths. The system only reads them,
        // but for the counts in `messages`.
        uninterrupted(|| unsafe { sendmmsg(fd, messages.as_mut_ptr(), n, 0) as isize })
    }
    pub fn receive(
        &self,
        socket: &impl Socket,
        buffer: &mut [u8],
        each: usize,
        got: &mut [Received],
    ) -> io::Result<usize> {
        let mut names = [Address::default(); MOST_MESSAGES];
        let mut controls = [Control::<i32>::default(); MOST_MESSAGES];
        let mut slices = [NO_SLICE; MOST_MESSAGES];
        let mut messages = [NO_MESSAGE; MOST_MESSAGES];
        let mut n = 0;
        let parts = buffer.chunks_exact_mut(each).take(got.len());
        for ((((part, name), control), slice), m) in parts
            .zip(&mut names)
            .zip(&mut controls)
            .zip(&mut slices)
            .zip(&mut messages)
        {
            *slice = Slice {
                base: part.as_mut_ptr().cast(),
                len: part.len(),
            };
            m.message = Message {
                name: (&raw mut *name).cast(),
                name_len: size_of::<Address>() as u32,
                data: &raw mut *slice,
                data_len: 1,
                control: (&raw mut *control).cast(),
                control_len: size_of::<Control<i32>>(),
                flags: 0,
            };
            n += 1;
        }
        let fd = socket.as_fd().as_raw_fd();
        // SAFETY: the descriptor is open while it is borrowed. The first `n` messages point
        // to parts of `buffer`, `names`, `controls` and `slices` that nothing else uses
        // until after the call, with their lengths. No time limit is given.
        let count = uninterrupted(|| unsafe {
            recvmmsg(fd, messages.as_mut_ptr(), n, MSG_WAITFORONE, null_mut()) as isize
        })?;
        for (i, m) in messages[..count].iter().enumerate() {
            let len = m.len as usize;
            let control = &controls[i];
            // Nothing else was asked for, so there is one control message at most.
            let joined = m.message.control_len >= Control::<i32>::LEN
                && (control.level, control.kind) == (SOL_UDP, UDP_GRO);
            let stride = match usize::try_from(control.value) {
                Ok(size) if joined && size > 0 => size,
                _ => len,
            };
            // An address of another family cannot come from a UDP socket. If it did, it
            // would carry nothing.
            got[i] = names[i]
                .read()
                .map_or_else(Received::default, |from| Received {
                    from,
                    len: len.min(each),
                    stride,
                });
        }
        Ok(count)
    }
}

/// Whether the system cuts messages into datagrams.
fn cuts() -> bool {
    let any = UdpSocket::bind("[::]:0").or_else(|_| UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)));
    any.is_ok_and(|socket| set(&socket, SOL_UDP, UDP_SEGMENT, 1500).is_ok())
}
fn is_v4(socket: &impl Socket) -> bool {
    let copy = socket.as_fd().try_clone_to_owned();
    copy.and_then(|fd| UdpSocket::from(fd).local_addr())
        .is_ok_and(|a| a.is_ipv4())
}
