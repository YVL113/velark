use velark::media::*;
fn first() -> Chunk<'static> {
    Chunk {
        frame: 42,
        timestamp: 80,
        index: 0,
        count: 2,
        data: b"a",
    }
}
#[test]
fn envelope() {
    assert_eq!(
        first().encode().unwrap(),
        [0, 0, 0, 42, 0, 0, 0, 80, 0, 0, 0, 2, 97]
    );
}
#[test]
fn parse() {
    let mut v = first().encode().unwrap();
    assert_eq!(Chunk::parse(&v), Some(first()));
    for n in 0..v.len() {
        assert!(Chunk::parse(&v[..n]).is_none());
    }
    for count in [0, 257, 65535u16] {
        v[10..12].copy_from_slice(&count.to_be_bytes());
        assert!(Chunk::parse(&v).is_none())
    }
}
#[test]
fn split() {
    assert!(chunks(0, 0, b"x", 12).is_none());
    assert!(chunks(0, 0, &[1; 257], 13).is_none());
    let v: Vec<_> = chunks(42, 80, b"ab", 13).unwrap().collect();
    assert_eq!(v[0], first());
    assert_eq!(v[1].data, b"b");
}
#[test]
fn reorder() {
    let p = first();
    let b = Chunk {
        index: 1,
        data: b"b",
        ..p
    };
    let mut a = Assembly::start(b).unwrap();
    assert_eq!(a.insert(Chunk { timestamp: 0, ..p }), Part::Invalid);
    assert_eq!(a.insert(Chunk { data: b"x", ..b }), Part::Duplicate);
    assert_eq!(a.insert(p), Part::Complete);
    assert_eq!(a.finish().unwrap(), b"ab");
}
#[test]
fn accounting() {
    let mut a = Assembly::start(first()).unwrap();
    a.insert(first());
    assert_eq!(a.buffered(), 1);
    assert!(a.finish().is_none());
}
use std::time::{Duration, Instant};
#[test]
fn loss() {
    let n = Instant::now();
    let ttl = Duration::from_millis(20);
    let mut a = TimedFrame::start(first(), n, ttl).unwrap();
    assert_eq!(a.insert(first(), n + ttl / 2), Some(Part::Duplicate));
    assert_eq!(
        a.insert(
            Chunk {
                index: 1,
                ..first()
            },
            n + ttl
        ),
        None
    );
    assert!(a.finish(n + ttl).is_none());
}
#[test]
fn newest() {
    let n = Instant::now();
    let mut r = Reassembler::new(Duration::from_secs(1));
    let old = Chunk {
        frame: u32::MAX,
        ..first()
    };
    let new = Chunk {
        frame: 0,
        count: 1,
        ..first()
    };
    assert!(r.push(old, n).is_none());
    assert_eq!(r.push(new, n).unwrap().frame, 0);
    assert!(r.push(new, n).is_none());
    assert!(r.push(old, n).is_none());
}
mod reordering {
    use super::*;
    const TTL: Duration = Duration::from_millis(50);

    fn part(frame: u32, index: u16) -> Chunk<'static> {
        Chunk {
            frame,
            index,
            data: [b"a", b"b"][usize::from(index)],
            ..first()
        }
    }
    fn holding(frames: usize) -> Reassembler {
        Reassembler::new(TTL).with_pending(frames).unwrap()
    }

    #[test]
    fn bounds() {
        for frames in [0, MAX_PENDING + 1, usize::MAX] {
            assert!(Reassembler::new(TTL).with_pending(frames).is_none());
        }
        assert!(Reassembler::new(TTL).with_pending(MAX_PENDING).is_some());
    }

    #[test]
    fn packets_swapped_across_a_boundary_cost_a_frame_only_by_default() {
        let n = Instant::now();
        for (frames, delivered) in [(1, vec![0]), (2, vec![u32::MAX, 0])] {
            let mut r = holding(frames);
            let mut out = Vec::new();
            for p in [part(u32::MAX, 0), part(0, 0), part(u32::MAX, 1), part(0, 1)] {
                out.extend(r.push(p, n).map(|s| {
                    assert_eq!(s.data, b"ab");
                    s.frame
                }));
            }
            assert_eq!(out, delivered);
        }
    }

    #[test]
    fn a_completed_frame_drops_the_older_ones() {
        let n = Instant::now();
        let mut r = holding(3);
        for frame in [1, 2, 3] {
            assert!(r.push(part(frame, 0), n).is_none());
        }
        assert_eq!(r.push(part(2, 1), n).unwrap().frame, 2);
        assert!(r.push(part(1, 1), n).is_none());
        assert!(r.push(part(2, 1), n).is_none());
        assert_eq!(r.push(part(3, 1), n).unwrap().frame, 3);
    }

    #[test]
    fn the_oldest_frame_gives_way_at_the_limit() {
        let n = Instant::now();
        let mut r = holding(2);
        for frame in [1, 2, 3] {
            r.push(part(frame, 0), n);
        }
        assert!(r.push(part(1, 1), n).is_none());
        assert_eq!(r.push(part(2, 1), n).unwrap().frame, 2);
    }

    #[test]
    fn each_frame_keeps_its_own_deadline() {
        let n = Instant::now();
        let mut r = holding(2);
        r.push(part(1, 0), n);
        r.push(part(2, 0), n + TTL / 2);
        assert!(r.push(part(1, 1), n + TTL).is_none());
        assert_eq!(r.push(part(2, 1), n + TTL).unwrap().frame, 2);
    }

    #[test]
    fn a_tight_budget_keeps_the_newest_frame() {
        let n = Instant::now();
        let cost = ReassemblyBudget::cost(2).unwrap();
        let budget = ReassemblyBudget::new(cost * 2);
        let mut r = Reassembler::with_budget(TTL, budget.clone())
            .with_pending(4)
            .unwrap();
        for frame in [1, 2, 3] {
            assert_eq!(r.try_push(part(frame, 0), n), Ok(None));
        }
        assert_eq!(budget.available(), 0);
        assert!(r.push(part(1, 1), n).is_none());
        assert_eq!(r.push(part(3, 1), n).unwrap().frame, 3);
        assert_eq!(budget.available(), cost * 2);
    }
}
#[test]
fn microphone() {
    let mut c = SampleClock::new(48000, u32::MAX).unwrap();
    assert_eq!(c.duration(480), Duration::from_millis(10));
    c.advance(480);
    assert_eq!(c.advance(480), 479);
}

mod shared_budget {
    use super::*;
    const TTL: Duration = Duration::from_secs(1);

    fn cost() -> usize {
        ReassemblyBudget::cost(2).unwrap()
    }

    #[test]
    fn bounds() {
        assert_eq!(ReassemblyBudget::cost(0), None);
        assert_eq!(ReassemblyBudget::cost(MAX_PARTS + 1), None);
        let n = Instant::now();
        let cap = ReassemblyBudget::cost(MAX_PARTS).unwrap();
        let budget = ReassemblyBudget::new(cap - 1);
        let mut r = Reassembler::with_budget(TTL, budget.clone());
        assert_eq!(
            r.try_push(
                Chunk {
                    count: MAX_PARTS,
                    ..first()
                },
                n
            ),
            Err(BudgetExhausted)
        );
        assert_eq!(budget.available(), cap - 1);
    }

    #[test]
    fn shared_admission_and_completion() {
        let n = Instant::now();
        let budget = ReassemblyBudget::new(cost());
        let mut a = Reassembler::with_budget(TTL, budget.clone());
        let mut b = Reassembler::with_budget(TTL, budget.clone());
        assert_eq!(a.try_push(first(), n), Ok(None));
        assert_eq!(budget.available(), 0);
        assert_eq!(b.try_push(first(), n), Err(BudgetExhausted));
        let last = Chunk {
            index: 1,
            data: b"b",
            ..first()
        };
        assert_eq!(a.try_push(last, n).unwrap().unwrap().data, b"ab");
        assert_eq!(budget.available(), cost());
        assert_eq!(b.try_push(last, n), Ok(None));
        assert_eq!(budget.available(), cost());
        b.try_push(
            Chunk {
                frame: 43,
                ..first()
            },
            n,
        )
        .unwrap();
        assert_eq!(budget.available(), 0);
        drop(b);
        assert_eq!(budget.available(), cost());
    }

    #[test]
    fn replacement_and_expiry_return_credit_once() {
        let n = Instant::now();
        let budget = ReassemblyBudget::new(cost());
        let mut r = Reassembler::with_budget(TTL, budget.clone());
        for frame in [41, 41, 42, 41, 43] {
            assert_eq!(r.try_push(Chunk { frame, ..first() }, n), Ok(None));
            assert_eq!(budget.available(), 0);
        }
        r.expire(n + TTL);
        r.expire(n + TTL);
        drop(r);
        assert_eq!(budget.available(), cost());
    }

    #[test]
    fn invalid_inputs_and_failed_setup_return_credit() {
        let n = Instant::now();
        let budget = ReassemblyBudget::new(cost());
        let mut r = Reassembler::with_budget(Duration::ZERO, budget.clone());
        assert_eq!(r.try_push(first(), n), Ok(None));
        assert_eq!(budget.available(), cost());
        let mut r = Reassembler::with_budget(TTL, budget.clone());
        assert_eq!(
            r.try_push(
                Chunk {
                    count: 0,
                    ..first()
                },
                n
            ),
            Ok(None)
        );
        assert_eq!(budget.available(), cost());
        assert!(
            r.try_push(
                Chunk {
                    count: 1,
                    ..first()
                },
                n
            )
            .unwrap()
            .is_some()
        );
        assert_eq!(budget.available(), cost());
    }

    #[test]
    fn concurrent_channels_share_one_cap() {
        let budget = ReassemblyBudget::new(cost() * 2);
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let mut r = Reassembler::with_budget(TTL, budget.clone());
                std::thread::spawn(move || {
                    let accepted = r.try_push(first(), Instant::now()).is_ok();
                    (r, accepted)
                })
            })
            .collect();
        let channels: Vec<_> = workers.into_iter().map(|w| w.join().unwrap()).collect();
        assert_eq!(channels.iter().filter(|(_, admitted)| *admitted).count(), 2);
        assert_eq!(budget.available(), 0);
        drop(channels);
        assert_eq!(budget.available(), 2 * cost());
    }
}

mod audio {
    use super::*;
    use velark::playout::{Admission::*, MAX_SLOTS, Playout};
    const STEP: Duration = Duration::from_millis(10);
    fn block(frame: u32) -> Chunk<'static> {
        Chunk {
            frame,
            count: 1,
            data: b"pcm",
            ..first()
        }
    }
    #[test]
    fn configuration() {
        let n = Instant::now();
        for cap in [0, MAX_SLOTS + 1, usize::MAX] {
            assert!(Playout::new(0, n, STEP, cap).is_none())
        }
        for t in [Duration::ZERO, Duration::MAX] {
            assert!(Playout::new(0, n, t, 1).is_none())
        }
        assert!(Playout::new(0, n, STEP, MAX_SLOTS).is_some());
    }
    #[test]
    fn reordered_audio_wraps() {
        let n = Instant::now();
        let mut p = Playout::new(u32::MAX, n + STEP, STEP, 3).unwrap();
        assert_eq!(p.insert(block(0), n), Buffered);
        assert_eq!(p.insert(block(u32::MAX), n), Buffered);
        assert_eq!(
            p.insert(
                Chunk {
                    data: b"override",
                    ..block(0)
                },
                n
            ),
            Duplicate
        );
        assert_eq!(p.insert(block(2), n), OutsideWindow);
        assert!(p.poll(n).is_none());
        let a = p.poll(n + STEP).unwrap();
        assert_eq!(a.frame, u32::MAX);
        assert!(a.sample.is_some());
        assert_eq!(p.poll(n + STEP * 2).unwrap().sample.unwrap().data, b"pcm");
        assert!(p.poll(n + STEP * 3).unwrap().sample.is_none());
    }
    #[test]
    fn invalid_and_late_do_not_replace() {
        let n = Instant::now();
        let mut p = Playout::new(42, n, STEP, 2).unwrap();
        assert_eq!(p.insert(first(), n), Invalid);
        assert_eq!(p.insert(block(42), n), Late);
        assert_eq!(p.insert(block(43), n), Buffered);
        assert!(p.poll(n).unwrap().sample.is_none());
        assert_eq!(p.insert(block(42), n), OutsideWindow);
        assert_eq!(p.poll(n + STEP).unwrap().sample.unwrap().frame, 43);
    }
    /// An hour of audio from a sender whose clock is `ppm` faster, over a network that delays
    /// each block by 40 to 60 ms. Returns the share of blocks played, and the average time
    /// from sending to playing in the last minute.
    fn an_hour(ppm: f64, follow: bool) -> (f64, f64) {
        const BLOCKS: u32 = 360_000;
        let begin = Instant::now();
        let sent = |i: u32| STEP.mul_f64(f64::from(i) / (1.0 + ppm * 1e-6));
        let first = begin + Duration::from_millis(80);
        let mut p = Playout::new(0, first, STEP, 16).unwrap();
        if follow {
            p = p.follow(Duration::from_millis(15));
        }
        let (mut played, mut delays, mut random) = (0, vec![], 1u32);
        // Packets keep their order here.
        let mut due = (0..BLOCKS)
            .map(|i| {
                random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (
                    i,
                    begin
                        + sent(i)
                        + Duration::from_micros(40_000 + u64::from(random >> 16) % 20_000),
                )
            })
            .peekable();
        while due.peek().is_some() {
            let now = p.next_deadline().unwrap();
            while let Some((i, at)) = due.next_if(|(_, at)| *at <= now) {
                p.insert(block(i), at);
            }
            if let Some(sample) = p.poll(now).unwrap().sample {
                played += 1;
                if sample.frame > BLOCKS - 6000 {
                    delays.push((now - begin - sent(sample.frame)).as_secs_f64());
                }
            }
        }
        let delay = delays.iter().sum::<f64>() / delays.len().max(1) as f64;
        (f64::from(played) / f64::from(BLOCKS), delay)
    }
    #[test]
    fn long_calls_survive_unequal_clocks() {
        // Fixed deadlines lose most of the call even if the clocks are ordinary ones.
        assert!(an_hour(-50.0, false).0 < 0.3);
        for ppm in [-200.0, -50.0, 0.0, 50.0, 200.0] {
            let (played, delay) = an_hour(ppm, true);
            assert!(played > 0.9999, "{played} at {ppm}");
            assert!((0.07..0.08).contains(&delay), "{delay} at {ppm}");
        }
    }
    #[test]
    fn a_much_slower_network_is_followed_at_once() {
        let begin = Instant::now();
        let mut p = Playout::new(0, begin + STEP * 3, STEP, 16).unwrap();
        p = p.follow(STEP);
        let mut played = vec![];
        for i in 0..1000 {
            // The way takes 10 ms at first and later 200.
            let delay = STEP * if i < 500 { 1 } else { 20 };
            let at = begin + STEP * i + delay;
            while p.next_deadline().unwrap() < at {
                let now = p.next_deadline().unwrap();
                played.extend(p.poll(now).unwrap().sample.map(|s| s.frame));
            }
            p.insert(block(i), at);
        }
        let after = played.iter().filter(|f| **f >= 500).count();
        assert!(after > 400, "{after}");
    }
    #[test]
    fn overdue_consumer_skips_without_clock_drift() {
        let n = Instant::now();
        let mut p = Playout::new(0, n + STEP, STEP, 4).unwrap();
        for id in 0..4 {
            p.insert(block(id), n);
        }
        let t = p.poll(n + STEP * 3 + Duration::from_millis(7)).unwrap();
        assert_eq!((t.frame, t.skipped, t.sample.unwrap().frame), (2, 2, 2));
        assert_eq!(p.next_deadline(), Some(n + STEP * 4));
        assert_eq!(p.poll(n + STEP * 4).unwrap().frame, 3);
        let t = p.poll(n + STEP * 100000).unwrap();
        assert_eq!(t.frame, 99999);
        assert!(t.sample.is_none());
        assert_eq!(p.insert(block(100000), n + STEP * 100000), Buffered);
    }
}
