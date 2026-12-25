use crate::media::{Chunk, Sample};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// Hard limit on stored single-chunk samples per stream.
pub const MAX_SLOTS: usize = 256;

#[derive(Debug, PartialEq, Eq)]
pub enum Admission {
    Buffered,
    Invalid,
    Duplicate,
    OutsideWindow,
    Late,
}

#[derive(Debug)]
pub struct Tick {
    pub frame: u32,
    /// Number of earlier ticks discarded because the local consumer stalled.
    pub skipped: u64,
    /// Missing at playout time. The caller chooses a concealment strategy.
    pub sample: Option<Sample>,
}

/// One equal-duration block per consecutive frame ID. Arrival timestamps are local.
pub struct Playout {
    next: u32,
    deadline: Option<Instant>,
    period: Duration,
    slots: VecDeque<Option<Sample>>,
    follow: Option<Follow>,
}

/// Time over which arrivals are judged.
const JUDGED: Duration = Duration::from_secs(2);
/// If all blocks are late for this long, waiting any longer spoils more than a jump.
const HOPELESS: Duration = Duration::from_millis(500);
/// A step is at most this fraction of the period, so that nobody hears it.
const FINE: i64 = 64;

/// Keeps the blocks that arrive last a margin ahead of their deadlines. In nanoseconds.
struct Follow {
    margin: i64,
    /// The least and the greatest time from arrival to deadline lately.
    spare: Option<(i64, i64)>,
    ticks: u32,
    /// How many blocks in a row were late, and the least time among them.
    late: (u32, i64),
    /// How much later the deadlines have yet to become.
    shift: i64,
}
impl Follow {
    fn arrived(&mut self, spare: i64) {
        let (least, most) = self.spare.unwrap_or((spare, spare));
        self.spare = Some((least.min(spare), most.max(spare)));
        self.late = match spare > 0 {
            true => (0, 0),
            false => (self.late.0 + 1, self.late.1.min(spare)),
        };
    }
    /// How much later the next deadline should be. The buffer holds blocks for `room`.
    fn step(&mut self, period: Duration, room: i64) -> i64 {
        if period * self.late.0 >= HOPELESS {
            let jump = self.margin - self.late.1;
            (self.ticks, self.spare, self.late, self.shift) = (0, None, (0, 0), 0);
            return jump;
        }
        let period = period.as_nanos() as i64;
        self.ticks += 1;
        if self.shift == 0 && i64::from(self.ticks) * period >= JUDGED.as_nanos() as i64 {
            self.ticks = 0;
            if let Some((least, most)) = self.spare.take() {
                // A single late block should not change much.
                let shift = (self.margin - least).clamp(-period, period);
                // Later deadlines are of no use to blocks that do not fit in.
                self.shift = shift.min((room - most).max(0));
            }
        }
        let step = self.shift.clamp(-period / FINE, period / FINE);
        self.shift -= step;
        if self.shift != 0 {
            // What arrived before says little about the new deadlines.
            (self.ticks, self.spare) = (0, None);
        }
        step
    }
}
impl Playout {
    /// Set the initial frame and its local deadline from trusted application state.
    /// Intervals must be between one millisecond and one second inclusive.
    pub fn new(first: u32, deadline: Instant, period: Duration, slots: usize) -> Option<Self> {
        if !(1..=MAX_SLOTS).contains(&slots)
            || !(Duration::from_millis(1)..=Duration::from_secs(1)).contains(&period)
        {
            return None;
        }
        let mut buffer = VecDeque::with_capacity(slots);
        buffer.resize_with(slots, || None);
        Some(Self {
            next: first,
            deadline: Some(deadline),
            period,
            slots: buffer,
            follow: None,
        })
    }

    /// Follow the clock of the sender and the delay of the network. No two clocks run
    /// equally fast, so with fixed deadlines all blocks of a long call are late in the end,
    /// or no longer fit in. Deadlines now move by up to 1/64 of the interval per block, so
    /// that the blocks which arrive last do so about `margin` ahead of them. If all are late
    /// for half a second, the deadlines jump.
    pub fn follow(mut self, margin: Duration) -> Self {
        let margin = margin.min(self.period * self.slots.len() as u32);
        self.follow = Some(Follow {
            margin: margin.as_nanos() as i64,
            spare: None,
            ticks: 0,
            late: (0, 0),
            shift: 0,
        });
        self
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Validate the entire block and its time slot before copying payload bytes.
    pub fn insert(&mut self, chunk: Chunk<'_>, arrival: Instant) -> Admission {
        if !chunk.valid() || chunk.count != 1 {
            return Admission::Invalid;
        }
        let index = chunk.frame.wrapping_sub(self.next) as usize;
        self.observe(index as u32 as i32, arrival);
        if index >= self.slots.len() {
            return Admission::OutsideWindow;
        }
        let Some(due) = self
            .deadline
            .and_then(|d| d.checked_add(self.period * index as u32))
        else {
            return Admission::Late;
        };
        if arrival >= due {
            return Admission::Late;
        }
        if self.slots[index].is_some() {
            return Admission::Duplicate;
        }
        self.slots[index] = Some(Sample {
            frame: chunk.frame,
            timestamp: chunk.timestamp,
            data: chunk.data.to_vec(),
        });
        Admission::Buffered
    }

    /// Note how early or late the block `ahead` of the next one is.
    fn observe(&mut self, ahead: i32, arrival: Instant) {
        let (Some(follow), Some(deadline)) = (&mut self.follow, self.deadline) else {
            return;
        };
        // Anything further off is another matter than a clock.
        if ahead.unsigned_abs() as usize <= 2 * self.slots.len() {
            let nanos = |d: Duration| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX);
            let early = nanos(deadline.saturating_duration_since(arrival));
            let late = nanos(arrival.saturating_duration_since(deadline));
            let ahead = i64::from(ahead) * nanos(self.period);
            follow.arrived(ahead.saturating_add(early).saturating_sub(late));
        }
    }

    /// Return the most recent due tick, skipping any older ones in bounded work.
    /// If the platform cannot represent the next deadline the buffer becomes inert.
    pub fn poll(&mut self, now: Instant) -> Option<Tick> {
        let elapsed = now.checked_duration_since(self.deadline?)?.as_nanos();
        let interval = self.period.as_nanos();
        let skipped = elapsed / interval;
        let frame = self.next.wrapping_add(skipped as u32);
        let sample = if skipped < self.slots.len() as u128 {
            self.slots[skipped as usize].take()
        } else {
            None
        };
        let discard = (skipped + 1).min(self.slots.len() as u128) as usize;
        for _ in 0..discard {
            self.slots.pop_front();
            self.slots.push_back(None);
        }
        self.next = frame.wrapping_add(1);
        let until_next = Duration::from_nanos((interval - elapsed % interval) as u64);
        let room = self.period * self.slots.len() as u32;
        let step = self
            .follow
            .as_mut()
            .map_or(0, |f| f.step(self.period, room.as_nanos() as i64));
        let by = Duration::from_nanos(step.unsigned_abs());
        self.deadline = now.checked_add(match step < 0 {
            true => until_next.saturating_sub(by),
            false => until_next + by,
        });
        Some(Tick {
            frame,
            skipped: u64::try_from(skipped).unwrap_or(u64::MAX),
            sample,
        })
    }
}
