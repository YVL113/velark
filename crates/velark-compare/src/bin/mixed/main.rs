//! A game, a remote desktop and a file transfer on one connection: does each kind of data
//! still get what it needs? Over velark-native and Quinn, one run at a time.
//!
//! `cargo run --release -p velark-compare --bin mixed -- [seconds] [runs] [paths]`,
//! defaults `20 3` and all paths, or those whose name contains the third argument. The
//! first two seconds of a run do not count. Runs differ in their losses.
mod load;
// The other binary uses what this one does not.
#[allow(dead_code)]
#[path = "../../relay.rs"]
mod relay;
mod transport;

use load::{Ages, Kind, Log, Span, TIMED};
use relay::{Path, Relay, Shape};
use std::{
    sync::{Arc, atomic::Ordering::Relaxed, mpsc},
    time::Duration,
};
use transport::{ALL, Error, Job, RECEIVE_BUFFER, Transport};

const WARM_UP: Duration = Duration::from_secs(2);
const MTU: usize = 1472;

struct Outcome {
    /// Positions, the newest position held, button presses and video frames.
    ages: [Ages; 4],
    /// Megabytes of the file per second.
    file: f64,
    /// Bytes on the wire in both directions per payload byte that arrived.
    wire: f64,
    /// 99th percentile of how late the sender ran, and the most that the relay did.
    late: Duration,
    behind: Duration,
}

fn measure(
    kind: Transport,
    path: Path,
    shape: Shape,
    span: Span,
    seed: u64,
) -> Result<Outcome, Error> {
    let log = Arc::new(Log::default());
    let (tell, to) = mpsc::channel();
    let (lossy, control) = mpsc::channel::<Arc<relay::Control>>();
    let job = Job {
        to,
        connected: Box::new(move || {
            if let Ok(c) = control.recv() {
                c.lossy.store(true, Relaxed);
            }
        }),
        span,
    };
    let (server, client) = transport::start(kind, job, log.clone())?;
    let relay = Relay::shaped(server, path, shape, seed)?;
    lossy.send(relay.control.clone())?;
    tell.send(relay.addr)?;
    let mut late = client.join().map_err(|_| "client panicked")??;
    late.sort_unstable();
    let [position, input, video] = TIMED.map(|k| log.ages(k));
    Ok(Outcome {
        ages: [position, log.state_ages(Kind::Position), input, video],
        file: log.file_rate(),
        wire: relay.control.bytes.load(Relaxed) as f64 / log.payload() as f64,
        late: late[(late.len() - 1) * 99 / 100],
        behind: Duration::from_micros(relay.control.behind.load(Relaxed)),
    })
}

/// A run is repeated if the machine held up the harness itself this much, judged by its
/// own lateness and never by what it measured.
const RELAY_BEHIND: Duration = Duration::from_millis(100);
const SENDER_LATE: Duration = Duration::from_millis(10);
const RETRIES: u32 = 3;

/// The classes in the order of [`Outcome::ages`], with their deadlines.
const CLASSES: [(&str, Kind); 4] = [
    ("positions, each", Kind::Position),
    ("newest position held", Kind::Position),
    ("button presses", Kind::Input),
    ("video frames", Kind::Video),
];

fn paths() -> [(&'static str, Path, Shape); 6] {
    let path = |rtt, loss| Path {
        one_way: Duration::from_millis(rtt) / 2,
        loss,
        outage: None,
    };
    let open = Shape {
        mtu: MTU,
        buffer: RECEIVE_BUFFER * 2,
        ..Shape::default()
    };
    // The queue holds one bandwidth-delay product.
    let narrow = Shape {
        rate: Some(20_000_000),
        queue: 100_000,
        ..open
    };
    let dip = Shape {
        dip: Some((Duration::from_secs(8), Duration::from_secs(5))),
        ..narrow
    };
    let jitter = Shape {
        jitter: Duration::from_millis(8),
        ..narrow
    };
    [
        ("unlimited loopback", path(0, 0.0), open),
        ("20 Mbit/s, 40 ms RTT", path(40, 0.0), narrow),
        ("20 Mbit/s, 40 ms RTT, 1 % loss", path(40, 1.0), narrow),
        ("20 Mbit/s, 40 ms RTT, 5 % loss", path(40, 5.0), narrow),
        ("20 Mbit/s, 40 ms RTT, 5 Mbit/s for 5 s", path(40, 0.0), dip),
        ("20 Mbit/s, 40 ms RTT, 8 ms jitter", path(40, 0.0), jitter),
    ]
}

/// The middle and the worst of a figure over all runs.
fn spread(runs: &[Outcome], high_is_good: bool, figure: impl Fn(&Outcome) -> f64) -> (f64, f64) {
    let mut all: Vec<f64> = runs.iter().map(figure).collect();
    all.sort_by(f64::total_cmp);
    if high_is_good {
        all.reverse();
    }
    (all[all.len() / 2], all[all.len() - 1])
}
fn ms(d: Duration) -> f64 {
    if d == Duration::MAX {
        f64::INFINITY
    } else {
        d.as_secs_f64() * 1e3
    }
}
fn cell((middle, worst): (f64, f64), digits: usize) -> String {
    let show = |v: f64| {
        if v.is_infinite() {
            "lost".into()
        } else {
            format!("{v:.digits$}")
        }
    };
    format!("{} ({})", show(middle), show(worst))
}

fn main() -> Result<(), Error> {
    let mut args = std::env::args().skip(1);
    let seconds: u64 = args.next().map_or(Ok(20), |a| a.parse())?;
    let seeds: u64 = args.next().map_or(Ok(3), |a| a.parse())?;
    let wanted = args.next().unwrap_or_default();
    let length = Duration::from_secs(seconds);
    if length <= WARM_UP || seeds == 0 {
        return Err("seconds must exceed 2, and runs be positive".into());
    }
    // Timers of one millisecond for every transport, not only where velark-native asks.
    let _timer = velark_sys::FineTimer::request();
    let span = Span {
        from: WARM_UP,
        to: length,
    };
    let chosen: Vec<_> = paths()
        .into_iter()
        .filter(|p| p.0.contains(&wanted))
        .collect();
    // Run by run, so that a busy spell of the machine falls on every transport.
    let mut all: Vec<[Vec<Outcome>; 3]> = chosen.iter().map(|_| Default::default()).collect();
    for seed in 1..=seeds {
        for (&(name, path, shape), results) in chosen.iter().zip(&mut all) {
            for (kind, runs) in ALL.into_iter().zip(results) {
                let mut tries = 0;
                let o = loop {
                    let o = measure(kind, path, shape, span, seed * 1000)
                        .map_err(|e| format!("{name}, {}: {e}", kind.name()))?;
                    eprintln!(
                        "run {seed}, {name}, {}: state p99 {:.0} ms, presses p99 {:.0} ms, \
                         video {:.1} %, file {:.2} MB/s, wire {:.2}, sender late p99 {:.1} ms, \
                         relay behind {:.0} ms",
                        kind.name(),
                        ms(o.ages[1].percentile(0.99)),
                        ms(o.ages[2].percentile(0.99)),
                        o.ages[3].in_time(Kind::Video.deadline()),
                        o.file,
                        o.wire,
                        ms(o.late),
                        ms(o.behind),
                    );
                    // Without a limit the relay is the bottleneck, and behind by nature.
                    let disturbed =
                        shape.rate.is_some() && (o.behind > RELAY_BEHIND || o.late > SENDER_LATE);
                    if !disturbed || tries == RETRIES {
                        break o;
                    }
                    tries += 1;
                    eprintln!("disturbed, repeating");
                };
                runs.push(o);
            }
        }
    }
    println!(
        "{seeds} runs of {seconds} s, the first 2 s not counted: median, and the worst run in brackets.\n"
    );
    println!("| Path, transport, class | In time % | p50 ms | p95 ms | p99 ms | p99.9 ms | Lost |");
    println!("|---|--:|--:|--:|--:|--:|--:|");
    for (&(name, ..), results) in chosen.iter().zip(&all) {
        println!("| **{name}** | | | | | | |");
        for (kind, runs) in ALL.into_iter().zip(results) {
            for (i, (class, of)) in CLASSES.into_iter().enumerate() {
                let at = |p| cell(spread(runs, false, |o| ms(o.ages[i].percentile(p))), 0);
                let lost = match i {
                    1 => "".into(),
                    _ => cell(spread(runs, false, |o| o.ages[i].lost() as f64), 0),
                };
                println!(
                    "| {}, {class} | {} | {} | {} | {} | {} | {lost} |",
                    kind.name(),
                    cell(spread(runs, true, |o| o.ages[i].in_time(of.deadline())), 1),
                    at(0.5),
                    at(0.95),
                    at(0.99),
                    at(0.999),
                );
            }
        }
    }
    println!("\n| Path | Transport | File MB/s | Wire / payload |");
    println!("|---|---|--:|--:|");
    for (&(name, ..), results) in chosen.iter().zip(&all) {
        for (kind, runs) in ALL.into_iter().zip(results) {
            println!(
                "| {name} | {} | {} | {} |",
                kind.name(),
                cell(spread(runs, true, |o| o.file), 2),
                cell(spread(runs, false, |o| o.wire), 2),
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tests that look at the clock take turns, or one starves the other.
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A known delay and a known loss, sent bare through the relay, must come out as such.
    #[test]
    fn a_known_path_is_measured_as_it_is() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let _timer = velark_sys::FineTimer::request();
        let server = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        server
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let path = Path {
            one_way: Duration::from_millis(30),
            loss: 20.0,
            outage: None,
        };
        let relay = Relay::start(server.local_addr().unwrap(), path, 7).unwrap();
        relay.control.lossy.store(true, Relaxed);
        let client = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let log = Arc::new(Log::default());
        let span = Span {
            from: Duration::ZERO,
            to: Duration::from_secs(5),
        };
        let mut plan = load::Schedule::new(log.start(span), span.to);
        let seen = log.clone();
        let sent = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done = sent.clone();
        let receiver = std::thread::spawn(move || {
            let mut buf = [0; 65536];
            // Silence only means the end once all has been sent.
            loop {
                let over = done.load(Relaxed);
                match server.recv(&mut buf) {
                    Ok(n) => seen.arrived(&buf[..n]),
                    Err(_) if over => return,
                    Err(_) => {}
                }
            }
        });
        while let Some(due) = plan.next() {
            relay::sleep_until(due);
            while let Some((kind, _, m)) = plan.take() {
                // One datagram each, so the small ones only.
                if kind == Kind::Position {
                    client.send_to(&m, relay.addr).unwrap();
                }
            }
        }
        sent.store(true, Relaxed);
        receiver.join().unwrap();
        let ages = log.ages(Kind::Position);
        // 300 sent, a fifth of them lost.
        assert!((40..80).contains(&ages.lost()), "{}", ages.lost());
        let middle = ms(ages.percentile(0.5));
        assert!((30.0..40.0).contains(&middle), "{middle} ms");
    }

    /// The same delay must come out of every transport, and nothing reliable may be lost.
    #[test]
    fn every_transport_is_measured_over_the_same_path() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let _timer = velark_sys::FineTimer::request();
        let path = Path {
            one_way: Duration::from_millis(30),
            loss: 0.0,
            outage: None,
        };
        // With a limit, or the file takes all of a small machine and nothing is on time.
        let shape = Shape {
            rate: Some(20_000_000),
            queue: 50_000,
            mtu: MTU,
            buffer: RECEIVE_BUFFER,
            ..Shape::default()
        };
        let span = Span {
            from: Duration::from_secs(1),
            to: Duration::from_secs(4),
        };
        for kind in ALL {
            let o = measure(kind, path, shape, span, 1).unwrap();
            // Never sooner than the path.
            for ages in &o.ages {
                assert!(ms(ages.percentile(0.0)) >= 30.0, "{kind:?}");
            }
            // The quickest positions show the path, with at most the 20 ms of its queue. How
            // many are late or lost is up to the transport, not to what measures it.
            let quick = ms(o.ages[0].percentile(0.05));
            assert!(quick < 60.0, "{kind:?}: {quick} ms");
            assert_eq!(o.ages[2].lost(), 0, "{kind:?}");
            assert!(o.file > 0.0 && o.wire > 1.0, "{kind:?}");
        }
        let lossy = Path { loss: 20.0, ..path };
        for kind in ALL {
            let o = measure(kind, lossy, shape, span, 1).unwrap();
            assert_eq!(o.ages[2].lost(), 0, "{kind:?} dropped a button press");
        }
    }
}
