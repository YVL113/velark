//! One KCP conversation per kind, sharing one UDP path.
use super::{Error, Job, any, run};
use crate::load::{KINDS, Kind, Log, Schedule};
use kcp::{KCP_OVERHEAD, Kcp, get_conv, get_sn};
use std::{
    io::{self, Write},
    net::SocketAddr,
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tokio::{net::UdpSocket, sync::oneshot, time};

const INTERVAL: i32 = 10;
const MTU: usize = 1400;
const PUSH: u8 = 81;
const ACK: u8 = 82;

/// Start both ends and stop the receiver when the client's drain ends.
pub(super) fn start(
    tell: mpsc::Sender<SocketAddr>,
    job: Job,
    log: Arc<Log>,
) -> JoinHandle<Result<(), Error>> {
    let (stop, done) = oneshot::channel();
    let length = job.length;
    let receiver = thread::spawn(move || run(server(tell, length, log, done)));
    thread::spawn(move || {
        let result = run(client(job));
        drop(stop);
        receiver.join().map_err(|_| "KCP server panicked")??;
        result
    })
}

// Each write is a whole datagram. Keep the boundaries until Tokio can send it.
struct Output(mpsc::SyncSender<Vec<u8>>);

impl Write for Output {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.try_send(data.to_vec()).map_err(io::Error::other)?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Pair {
    channels: [Kcp<Output>; 2],
    packets: mpsc::Receiver<Vec<u8>>,
}

impl Pair {
    fn new() -> Self {
        // Each default send window holds 32 messages, at most four MTUs here.
        let (out, packets) = mpsc::sync_channel(16);
        let channels = KINDS.map(|kind| {
            let mut kcp = Kcp::new(kind as u32, Output(out.clone()));
            kcp.set_nodelay(true, INTERVAL, 2, true);
            kcp
        });
        Self { channels, packets }
    }

    fn channel(&mut self, kind: Kind) -> &mut Kcp<Output> {
        &mut self.channels[kind as usize - 1]
    }

    fn tick(&mut self, now: u32) -> Result<(), Error> {
        for channel in &mut self.channels {
            channel.update(now)?;
        }
        Ok(())
    }

    fn send(&mut self, kind: Kind, message: &[u8]) -> Result<(), Error> {
        let channel = self.channel(kind);
        if channel.wait_snd() >= 4096 {
            return Err("KCP send queue full".into());
        }
        channel.send(message)?;
        channel.flush()?;
        Ok(())
    }

    fn receive(&mut self, kind: Kind, packet: &[u8], log: &Log) -> Result<(), Error> {
        let channel = self.channel(kind);
        channel.input(packet)?;
        let mut message = [0; MTU];
        loop {
            match channel.recv(&mut message) {
                Ok(n) => log.arrived(&message[..n]),
                Err(kcp::Error::RecvQueueEmpty) => break,
                Err(e) => return Err(e.into()),
            }
        }
        // This end only replies. Leave no ACKs queued between packets.
        channel.flush()?;
        Ok(())
    }

    async fn transmit(&mut self, socket: &UdpSocket) -> Result<(), Error> {
        while let Ok(packet) = self.packets.try_recv() {
            socket.send(&packet).await?;
        }
        Ok(())
    }
}

// Only the client sends data and each message fits one segment. Check every
// segment before input, since KCP can act on a prefix of a bad datagram.
fn validate(packet: &[u8], length: Duration, ack: bool, now: u32) -> Option<Kind> {
    if !(KCP_OVERHEAD..=MTU).contains(&packet.len()) {
        return None;
    }
    let conv = get_conv(packet);
    let kind = KINDS.into_iter().find(|k| *k as u32 == conv)?;
    let count = length.as_nanos().div_ceil(kind.every().as_nanos());
    let size = if ack { 0 } else { kind.len() };
    let mut segments = packet.chunks_exact(KCP_OVERHEAD + size);
    if !segments.remainder().is_empty() {
        return None;
    }
    for segment in &mut segments {
        let sn = get_sn(segment);
        let ts = u32::from_le_bytes(segment[8..12].try_into().ok()?);
        let una = u32::from_le_bytes(segment[16..20].try_into().ok()?);
        let len = u32::from_le_bytes(segment[20..24].try_into().ok()?);
        if get_conv(segment) != conv
            || segment[5] != 0
            || len as usize != size
            || u128::from(sn) >= count
            || sn >= i32::MAX as u32
        {
            return None;
        }
        if ack {
            // KCP subtracts echoed timestamps as signed milliseconds.
            if segment[4] != ACK || ts > now || u128::from(una) > count {
                return None;
            }
        } else {
            let data = &segment[KCP_OVERHEAD..];
            if segment[4] != PUSH
                || una != 0
                || Kind::of(data) != Some(kind)
                || data[1..5] != sn.to_be_bytes()
            {
                return None;
            }
        }
    }
    Some(kind)
}

async fn server(
    tell: mpsc::Sender<SocketAddr>,
    length: Duration,
    log: Arc<Log>,
    mut done: oneshot::Receiver<()>,
) -> Result<(), Error> {
    let socket = UdpSocket::bind(any()).await?;
    let mut pair = Pair::new();
    let start = Instant::now();
    tell.send(socket.local_addr()?)?;
    let mut connected = false;
    let mut buf = [0; MTU + 1];
    loop {
        let (n, from) = tokio::select! {
            _ = &mut done => return Ok(()),
            packet = socket.recv_from(&mut buf) => packet?,
        };
        let packet = &buf[..n];
        let Some(kind) = validate(packet, length, false, 0) else {
            continue;
        };
        if !connected {
            socket.connect(from).await?;
            connected = true;
        }
        pair.tick(millis(start)?)?;
        pair.receive(kind, packet, &log)?;
        pair.transmit(&socket).await?;
    }
}

fn millis(start: Instant) -> Result<u32, Error> {
    // Leave headroom for KCP's signed clock differences and RTT estimator.
    let elapsed = start.elapsed().as_millis();
    if elapsed > (i32::MAX / 4) as u128 {
        return Err("run too long for KCP clock".into());
    }
    Ok(elapsed as u32)
}

async fn client(job: Job) -> Result<(), Error> {
    let socket = UdpSocket::bind(any()).await?;
    socket.connect(job.to.recv()?).await?;
    let mut pair = Pair::new();
    let mut buf = [0; MTU + 1];
    (job.connected)();
    let start = Instant::now();
    let mut plan = Schedule::new(job.length);
    let mut timer = time::interval(Duration::from_millis(INTERVAL as u64));
    timer.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut end = None;
    loop {
        let next = plan.next();
        let wake = match next {
            Some((at, _)) => at,
            None => *end.get_or_insert_with(|| Instant::now() + job.drain),
        };
        tokio::select! {
            () = time::sleep_until(wake.into()) => {
                let Some((_, kind)) = next else { return Ok(()) };
                pair.tick(millis(start)?)?;
                pair.send(kind, &plan.take(kind))?;
            }
            n = socket.recv(&mut buf) => {
                let packet = &buf[..n?];
                let now = millis(start)?;
                pair.tick(now)?;
                if let Some(kind) = validate(packet, job.length, true, now) {
                    pair.channel(kind).input(packet)?;
                }
            }
            _ = timer.tick() => pair.tick(millis(start)?)?,
        }
        pair.transmit(&socket).await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Kind::{Event, Voice};

    const LENGTH: Duration = Duration::from_millis(50);

    fn packet(pair: &Pair) -> Vec<u8> {
        pair.packets.try_recv().unwrap()
    }

    #[test]
    fn lost_voice_does_not_block_events_and_the_timer_repairs_it() {
        let mut plan = Schedule::new(LENGTH);
        let log = Log::default();
        let (mut client, mut server) = (Pair::new(), Pair::new());
        client.tick(0).unwrap();
        server.tick(0).unwrap();
        let mut deliver = |client: &mut Pair, data: &[u8], now| {
            let kind = validate(data, LENGTH, false, 0).unwrap();
            server.receive(kind, data, &log).unwrap();
            let ack = packet(&server);
            assert_eq!(validate(&ack, LENGTH, true, now), Some(kind));
            client.channel(kind).input(&ack).unwrap();
        };

        client.send(Voice, &plan.take(Voice)).unwrap();
        let lost = packet(&client);
        client.send(Event, &plan.take(Event)).unwrap();
        let event = packet(&client);
        deliver(&mut client, &event, 0);
        assert_eq!(log.ages(Event, LENGTH).lost(), 0);
        assert_eq!(client.channel(Event).wait_snd(), 0);

        client.tick(20).unwrap();
        client.send(Voice, &plan.take(Voice)).unwrap();
        let second = packet(&client);
        deliver(&mut client, &second, 20);
        assert_eq!(log.ages(Voice, LENGTH).lost(), 3);

        // No further sends. Only the timer can repair the gap during drain.
        client.tick(200).unwrap();
        let repair = packet(&client);
        assert_eq!(get_sn(&repair), get_sn(&lost));
        deliver(&mut client, &repair, 200);
        assert_eq!(log.ages(Voice, LENGTH).lost(), 1);
        assert_eq!(client.channel(Voice).wait_snd(), 0);
    }

    #[test]
    fn two_later_acks_trigger_fast_resend_before_timeout() {
        let mut plan = Schedule::new(LENGTH);
        let log = Log::default();
        let (mut client, mut server) = (Pair::new(), Pair::new());
        server.tick(0).unwrap();
        for now in [0, 20, 40] {
            client.tick(now).unwrap();
            client.send(Voice, &plan.take(Voice)).unwrap();
            let data = packet(&client);
            if now != 0 {
                server.receive(Voice, &data, &log).unwrap();
                client.channel(Voice).input(&packet(&server)).unwrap();
            }
        }
        assert!(client.packets.try_recv().is_err());
        client.tick(50).unwrap();
        let repair = packet(&client);
        assert_eq!(get_sn(&repair), 0);
        server.receive(Voice, &repair, &log).unwrap();
        assert_eq!(log.ages(Voice, LENGTH).lost(), 0);
    }

    #[test]
    fn check_every_segment_before_input() {
        let mut client = Pair::new();
        let mut plan = Schedule::new(LENGTH);
        client.tick(0).unwrap();
        client.send(Event, &plan.take(Event)).unwrap();
        let data = packet(&client);
        for end in 0..data.len() {
            assert_eq!(validate(&data[..end], LENGTH, false, 0), None);
        }
        let both = [data.as_slice(), &data].concat();
        assert_eq!(validate(&both, LENGTH, false, 0), Some(Event));
        // Conversation, command, fragment, sequence, UNA, length, kind, message id.
        for offset in [0, 4, 5, 12, 16, 20, KCP_OVERHEAD, KCP_OVERHEAD + 1] {
            let mut bad = both.clone();
            bad[data.len() + offset] = 255;
            assert_eq!(validate(&bad, LENGTH, false, 0), None, "offset {offset}");
        }
        let mut server = Pair::new();
        server.tick(0).unwrap();
        server.receive(Event, &data, &Log::default()).unwrap();
        let mut ack = packet(&server);
        assert_eq!(validate(&ack, LENGTH, true, 0), Some(Event));
        ack[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(validate(&ack, LENGTH, true, 0), None);
    }
}
