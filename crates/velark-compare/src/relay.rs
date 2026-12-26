//! A UDP relay between one client and one server that delays and loses packets.
use std::{
    collections::{BTreeMap, VecDeque},
    io,
    net::{SocketAddr, UdpSocket},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// IPv4 and UDP headers of each packet.
const HEADERS: usize = 28;

#[derive(Clone, Copy, Debug)]
pub struct Path {
    pub one_way: Duration,
    /// Average loss in percent.
    pub loss: f64,
    /// Lose everything for this long on average, instead of single packets. Outages come
    /// and go with time, so a sender that falls silent does not prolong one.
    pub outage: Option<Duration>,
}

/// What a path does besides delaying and losing, the same in both directions. By default
/// nothing.
#[derive(Clone, Copy, Debug, Default)]
pub struct Shape {
    /// Bits per second of the bottleneck, IP and UDP headers included.
    pub rate: Option<u64>,
    /// Bytes that may wait for the bottleneck. A packet that does not fit is dropped.
    pub queue: usize,
    /// Start and length of a time with a quarter of the rate, from the first packet after
    /// [`Control::lossy`] is set.
    pub dip: Option<(Duration, Duration)>,
    /// Each packet takes up to this much longer, so packets overtake each other.
    pub jitter: Duration,
    /// Largest UDP payload that gets through, or 0 for no limit.
    pub mtu: usize,
    /// Receive buffer to ask for, so that the relay itself loses no bursts.
    pub buffer: usize,
}

/// The queue in front of a link of limited rate. It takes the time from its caller.
#[derive(Default)]
struct Bottleneck {
    /// When each waiting packet will have left, and its size.
    waiting: VecDeque<(Instant, usize)>,
    bytes: usize,
    dips_at: Option<Instant>,
}
impl Bottleneck {
    /// When a packet of `len` bytes has left, unless the queue is full.
    fn pass(&mut self, shape: &Shape, now: Instant, len: usize) -> Option<Instant> {
        let Some(rate) = shape.rate else {
            return Some(now);
        };
        while self.waiting.front().is_some_and(|w| w.0 <= now) {
            self.bytes -= self.waiting.pop_front().map_or(0, |w| w.1);
        }
        if self.bytes + len > shape.queue {
            return None;
        }
        let start = self.waiting.back().map_or(now, |w| w.0);
        let dipped = shape
            .dip
            .zip(self.dips_at)
            .is_some_and(|((_, lasts), at)| start >= at && start < at + lasts);
        let rate = if dipped { rate / 4 } else { rate };
        let left = start + Duration::from_nanos(len as u64 * 8_000_000_000 / rate);
        self.waiting.push_back((left, len));
        self.bytes += len;
        Some(left)
    }
}

/// xorshift64*, so that every transport meets the same sequence of losses.
struct Rng(u64);
impl Rng {
    /// Between 0 and 1.
    fn unit(&mut self) -> f64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        let x = self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11;
        x as f64 / (1u64 << 53) as f64
    }
    fn chance(&mut self, percent: f64) -> bool {
        self.unit() * 100.0 < percent
    }
    /// Exponentially distributed, so the end is never foreseeable.
    fn wait(&mut self, mean: Duration) -> Duration {
        mean.mul_f64(-(1.0 - self.unit()).ln())
    }
}

/// Decides which packets are lost. It takes the time from its caller.
struct Losses {
    path: Path,
    rng: Rng,
    losing: bool,
    flips: Option<Instant>,
}
impl Losses {
    fn new(path: Path, seed: u64) -> Self {
        Self {
            path,
            rng: Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1),
            losing: true,
            flips: None,
        }
    }
    fn take(&mut self, now: Instant) -> bool {
        let loss = self.path.loss;
        let Some(outage) = self.path.outage else {
            return self.rng.chance(loss);
        };
        let mut at = self.flips.unwrap_or(now);
        while at <= now {
            self.losing = !self.losing;
            let up = outage.mul_f64((100.0 - loss) / loss);
            at += self.rng.wait(if self.losing { outage } else { up });
        }
        self.flips = Some(at);
        self.losing
    }
}

#[derive(Default)]
pub struct Control {
    /// Losses begin once this is set. The delay applies from the start.
    pub lossy: AtomicBool,
    stop: AtomicBool,
    /// Bytes that entered the relay in either direction since then, as IPv4 packets.
    pub bytes: AtomicU64,
    /// Most microseconds that the relay sent a packet later than planned since then. A
    /// large figure tells that the machine disturbed a run.
    pub behind: AtomicU64,
}

pub struct Relay {
    pub addr: SocketAddr,
    pub control: Arc<Control>,
}
impl Relay {
    pub fn start(server: SocketAddr, path: Path, seed: u64) -> io::Result<Self> {
        Self::shaped(server, path, Shape::default(), seed)
    }
    pub fn shaped(server: SocketAddr, path: Path, shape: Shape, seed: u64) -> io::Result<Self> {
        let front = UdpSocket::bind("127.0.0.1:0")?;
        let back = UdpSocket::bind("127.0.0.1:0")?;
        back.connect(server)?;
        if shape.buffer > 0 {
            for socket in [&front, &back] {
                velark_sys::udp::set_receive_buffer(socket, shape.buffer)?;
            }
        }
        let addr = front.local_addr()?;
        let control = Arc::new(Control::default());
        let client = Arc::new(Mutex::new(None));
        for up in [true, false] {
            let from = if up { &front } else { &back }.try_clone()?;
            let to = if up { &back } else { &front }.try_clone()?;
            // Only to notice the end. Delivery does not depend on it.
            from.set_read_timeout(Some(Duration::from_millis(200)))?;
            let (queue, due) = mpsc::channel::<(Instant, Vec<u8>)>();
            let sending = control.clone();
            let (control, learned) = (control.clone(), client.clone());
            thread::spawn(move || {
                receive(
                    &from,
                    &control,
                    path,
                    shape,
                    seed + u64::from(up),
                    &queue,
                    |addr| {
                        if up {
                            *learned.lock().unwrap() = Some(addr);
                        }
                    },
                );
            });
            let (client, control) = (client.clone(), sending);
            thread::spawn(move || {
                let send = |at: Instant, packet: &[u8]| {
                    if control.lossy.load(Relaxed) {
                        let behind = at.elapsed().as_micros() as u64;
                        control.behind.fetch_max(behind, Relaxed);
                    }
                    // A closed port is the transport's concern, as on a real network.
                    let _ = if up {
                        to.send(packet)
                    } else {
                        let client = *client.lock().unwrap();
                        client.map_or(Ok(0), |c| to.send_to(packet, c))
                    };
                };
                if shape.jitter.is_zero() {
                    // The delay is constant, so packets leave in the order they came.
                    for (at, packet) in due {
                        sleep_until(at);
                        send(at, &packet);
                    }
                } else {
                    in_order_of_time(&due, send);
                }
            });
        }
        Ok(Self { addr, control })
    }
}
impl Drop for Relay {
    fn drop(&mut self) {
        self.control.stop.store(true, Relaxed);
    }
}

/// In short steps, because macOS may end a sleep of 30 ms more than 60 ms late.
pub fn sleep_until(at: Instant) {
    while let Some(left) = at.checked_duration_since(Instant::now())
        && !left.is_zero()
    {
        thread::sleep(left.min(Duration::from_millis(1)));
    }
}
/// Send each packet at its time, whenever it came.
fn in_order_of_time(due: &mpsc::Receiver<(Instant, Vec<u8>)>, send: impl Fn(Instant, &[u8])) {
    let mut held = BTreeMap::new();
    let mut count = 0u64;
    let mut open = true;
    while open || !held.is_empty() {
        if held.is_empty() {
            let Ok((at, packet)) = due.recv() else { return };
            held.insert((at, count), packet);
            count += 1;
        }
        loop {
            match due.try_recv() {
                Ok((at, packet)) => held.insert((at, count), packet),
                Err(e) => {
                    open = e == mpsc::TryRecvError::Empty;
                    break;
                }
            };
            count += 1;
        }
        while let Some(first) = held.first_entry()
            && first.key().0 <= Instant::now()
        {
            let at = first.key().0;
            send(at, &first.remove());
        }
        if let Some((at, _)) = held.keys().next() {
            // Short, to notice a packet that has to leave before this one.
            let wait = at.saturating_duration_since(Instant::now());
            thread::sleep(wait.min(Duration::from_micros(500)));
        }
    }
}

fn receive(
    from: &UdpSocket,
    control: &Control,
    path: Path,
    shape: Shape,
    seed: u64,
    queue: &mpsc::Sender<(Instant, Vec<u8>)>,
    seen: impl Fn(SocketAddr),
) {
    let mut losses = Losses::new(path, seed);
    let mut link = Bottleneck::default();
    let mut jitter = Rng(seed.wrapping_mul(0xD6E8_FEB8_6659_FD93) | 1);
    let mut buf = [0; 2048];
    while !control.stop.load(Relaxed) {
        let Ok((n, addr)) = from.recv_from(&mut buf) else {
            continue;
        };
        let now = Instant::now();
        seen(addr);
        if control.lossy.load(Relaxed) {
            control.bytes.fetch_add((n + HEADERS) as u64, Relaxed);
            if let Some((after, _)) = shape.dip {
                link.dips_at.get_or_insert(now + after);
            }
            if losses.take(now) {
                continue;
            }
        }
        if shape.mtu > 0 && n > shape.mtu {
            continue;
        }
        let Some(left) = link.pass(&shape, now, n + HEADERS) else {
            continue;
        };
        let at = left + path.one_way + shape.jitter.mul_f64(jitter.unit());
        if queue.send((at, buf[..n].to_vec())).is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sends a packet every `every` and returns which of them arrived.
    fn arrivals(path: Path, count: u32, every: Duration) -> Vec<bool> {
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        server
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let relay = Relay::start(server.local_addr().unwrap(), path, 7).unwrap();
        relay.control.lossy.store(true, Relaxed);
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (start, to) = (Instant::now(), relay.addr);
        // Read meanwhile, or the server's socket buffer overflows.
        let control = relay.control.clone();
        let sender = thread::spawn(move || {
            for i in 0..count {
                thread::sleep((start + every * i).saturating_duration_since(Instant::now()));
                // On a busy machine the relay may fall behind. Wait for it, or its socket
                // buffer overflows as well.
                while u64::from(i) * 32 > control.bytes.load(Relaxed) + 100 * 32 {
                    thread::sleep(Duration::from_micros(100));
                }
                client.send_to(&i.to_be_bytes(), to).unwrap();
            }
        });
        let (mut got, mut buf) = (vec![false; count as usize], [0; 4]);
        while !sender.is_finished() || got.iter().all(|g| !g) {
            while server.recv(&mut buf).is_ok() {
                assert!(start.elapsed() >= path.one_way);
                got[u32::from_be_bytes(buf) as usize] = true;
            }
        }
        sender.join().unwrap();
        assert_eq!(relay.control.bytes.load(Relaxed), u64::from(count) * 32);
        got
    }
    fn lost(got: &[bool]) -> f64 {
        100.0 * got.iter().filter(|g| !**g).count() as f64 / got.len() as f64
    }

    #[test]
    fn loses_as_much_as_asked_and_delays_the_rest() {
        let path = Path {
            one_way: Duration::from_millis(30),
            loss: 20.0,
            outage: None,
        };
        let got = arrivals(path, 4000, Duration::from_micros(100));
        assert!((15.0..25.0).contains(&lost(&got)), "{} %", lost(&got));
    }
    /// On a clock of its own, since a busy machine bunches packets up.
    #[test]
    fn an_outage_takes_neighbors_together() {
        let path = Path {
            one_way: Duration::from_millis(30),
            loss: 20.0,
            outage: Some(Duration::from_millis(20)),
        };
        let (start, mut losses) = (Instant::now(), Losses::new(path, 7));
        let got: Vec<_> = (0..200_000)
            .map(|i| !losses.take(start + Duration::from_micros(500) * i))
            .collect();
        assert!((17.0..23.0).contains(&lost(&got)), "{} %", lost(&got));
        // One every 100 ms on average.
        let runs = got.windows(2).filter(|w| w[0] && !w[1]).count();
        assert!((800..1200).contains(&runs), "{runs} outages in 100 s");
    }

    /// On a clock of its own.
    #[test]
    fn a_bottleneck_holds_its_rate_and_drops_what_the_queue_cannot_take() {
        let shape = Shape {
            rate: Some(8_000_000),
            queue: 10_000,
            dip: Some((Duration::ZERO, Duration::from_secs(1))),
            ..Shape::default()
        };
        let (mut link, start) = (Bottleneck::default(), Instant::now());
        // Ten packets of 1000 bytes fit, and at 8 Mbit/s one leaves every millisecond.
        let left: Vec<_> = (0..20)
            .filter_map(|_| link.pass(&shape, start, 1000))
            .collect();
        assert_eq!(left.len(), 10);
        assert_eq!(left[9] - start, Duration::from_millis(10));
        // During a dip a quarter of that.
        let later = start + Duration::from_secs(1);
        link.dips_at = Some(later);
        let left = link.pass(&shape, later, 1000).unwrap();
        assert_eq!(left - later, Duration::from_millis(4));
    }
}
