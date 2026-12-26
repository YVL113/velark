//! The four kinds of data of one session, and how their delivery is judged.
use std::{
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

/// A player's position, of which only the newest matters; a button press, which must
/// arrive in order; a video frame; and a part of a file.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Position = 1,
    Input = 2,
    Video = 3,
    File = 4,
}
/// Those sent on a schedule. The file takes what is left.
pub const TIMED: [Kind; 3] = [Kind::Position, Kind::Input, Kind::Video];
/// Kind, number, time and length.
pub const HEADER: usize = 17;
pub const INPUT_LEN: usize = 32;
pub const CHUNK: usize = 16 * 1024;
const KEY_EVERY: u32 = 60;

impl Kind {
    pub fn of(message: &[u8]) -> Option<Self> {
        [Kind::Position, Kind::Input, Kind::Video, Kind::File]
            .into_iter()
            .find(|k| message.first() == Some(&(*k as u8)))
    }
    /// Time between two messages of a kind that has a schedule.
    pub fn every(self) -> Duration {
        match self {
            Kind::Position => Duration::from_nanos(1_000_000_000 / 60),
            Kind::Video => Duration::from_nanos(1_000_000_000 / 30),
            _ => Duration::from_millis(50),
        }
    }
    /// Video averages 2 Mbit/s, with a key frame every two seconds.
    pub fn len(self, number: u32) -> usize {
        match self {
            Kind::Position => 64,
            Kind::Input => INPUT_LEN,
            Kind::Video if number.is_multiple_of(KEY_EVERY) => 50_000,
            Kind::Video => 7_500,
            Kind::File => CHUNK,
        }
    }
    /// Later than this it is of little use.
    pub fn deadline(self) -> Duration {
        match self {
            Kind::Position => Duration::from_millis(100),
            _ => Duration::from_millis(200),
        }
    }
}

/// When the run starts to count and when sending ends, from the start of the schedule.
#[derive(Clone, Copy)]
pub struct Span {
    pub from: Duration,
    pub to: Duration,
}

struct Arrival {
    kind: Kind,
    number: u32,
    at: Duration,
}

/// What the receiver saw. Sender and receiver share a process, so one clock serves both.
#[derive(Default)]
pub struct Log {
    start: OnceLock<Instant>,
    arrivals: Mutex<Vec<Arrival>>,
    /// Bytes of the file that arrived, and those of them inside the span.
    pub file: AtomicU64,
    file_counted: AtomicU64,
    span: OnceLock<Span>,
}
impl Log {
    /// The schedule starts now.
    pub fn start(&self, span: Span) -> Instant {
        self.span.set(span).ok().expect("one start");
        *self.start.get_or_init(Instant::now)
    }
    fn now(&self) -> Duration {
        self.start.get().map_or(Duration::ZERO, Instant::elapsed)
    }
    /// Record a whole message of a kind that has a schedule.
    pub fn arrived(&self, message: &[u8]) {
        let kind = Kind::of(message).expect("a known kind");
        let number = u32::from_be_bytes(message[1..5].try_into().unwrap());
        assert_eq!(message.len(), kind.len(number), "message boundaries kept");
        self.record(kind, number, self.now());
    }
    fn record(&self, kind: Kind, number: u32, at: Duration) {
        let arrival = Arrival { kind, number, at };
        self.arrivals.lock().unwrap().push(arrival);
    }
    pub fn file_arrived(&self, bytes: usize) {
        self.file.fetch_add(bytes as u64, Relaxed);
        let now = self.now();
        if self.span.get().is_some_and(|s| now >= s.from && now < s.to) {
            self.file_counted.fetch_add(bytes as u64, Relaxed);
        }
    }
    pub fn file_rate(&self) -> f64 {
        let s = self.span.get().expect("started");
        self.file_counted.load(Relaxed) as f64 / (s.to - s.from).as_secs_f64() / 1e6
    }
    /// Payload bytes that arrived at all, each message once.
    pub fn payload(&self) -> u64 {
        let arrivals = self.arrivals.lock().unwrap();
        let mut seen = std::collections::HashSet::new();
        let messages: u64 = arrivals
            .iter()
            .filter(|a| seen.insert((a.kind as u8, a.number)))
            .map(|a| a.kind.len(a.number) as u64)
            .sum();
        messages + self.file.load(Relaxed)
    }
    /// How many of the messages of this kind sent so far have not arrived.
    pub fn missing(&self, kind: Kind, until: Duration) -> usize {
        let sent = until.as_nanos().div_ceil(kind.every().as_nanos()) as usize;
        let arrivals = self.arrivals.lock().unwrap();
        let mut got = vec![false; sent];
        for a in arrivals.iter().filter(|a| a.kind == kind) {
            if let Some(g) = got.get_mut(a.number as usize) {
                *g = true;
            }
        }
        got.iter().filter(|g| !**g).count()
    }
    /// Age on arrival of every message due in the span. Its age counts from the time it
    /// was due, so a sender that is held up does not hide the wait.
    pub fn ages(&self, kind: Kind) -> Ages {
        let span = *self.span.get().expect("started");
        let first = span.from.as_nanos().div_ceil(kind.every().as_nanos()) as u32;
        let end = span.to.as_nanos().div_ceil(kind.every().as_nanos()) as u32;
        let mut ages = vec![Duration::MAX; (end - first) as usize];
        for a in self.arrivals.lock().unwrap().iter() {
            if a.kind == kind && (first..end).contains(&a.number) {
                let age = a.at.saturating_sub(kind.every() * a.number);
                let slot = &mut ages[(a.number - first) as usize];
                *slot = (*slot).min(age);
            }
        }
        Ages::new(ages)
    }
    /// The age of the newest state that the receiver holds, looked at every millisecond.
    pub fn state_ages(&self, kind: Kind) -> Ages {
        let span = *self.span.get().expect("started");
        let arrivals = self.arrivals.lock().unwrap();
        let mut of_kind: Vec<_> = arrivals.iter().filter(|a| a.kind == kind).collect();
        of_kind.sort_by_key(|a| a.at);
        let (mut next, mut newest) = (0, None::<u32>);
        let mut ages = Vec::new();
        let mut t = span.from;
        while t < span.to {
            while let Some(a) = of_kind.get(next).filter(|a| a.at <= t) {
                newest = newest.max(Some(a.number));
                next += 1;
            }
            ages.push(newest.map_or(Duration::MAX, |n| t.saturating_sub(kind.every() * n)));
            t += Duration::from_millis(1);
        }
        Ages::new(ages)
    }
}

pub struct Ages(Vec<Duration>);
impl Ages {
    fn new(mut ages: Vec<Duration>) -> Self {
        ages.sort_unstable();
        Self(ages)
    }
    pub fn percentile(&self, p: f64) -> Duration {
        self.0[((self.0.len() - 1) as f64 * p) as usize]
    }
    fn later_than(&self, limit: Duration) -> usize {
        self.0.len() - self.0.partition_point(|a| *a <= limit)
    }
    /// Percentage within the limit.
    pub fn in_time(&self, limit: Duration) -> f64 {
        100.0 - 100.0 * self.later_than(limit) as f64 / self.0.len() as f64
    }
    pub fn lost(&self) -> usize {
        self.later_than(Duration::MAX - Duration::from_nanos(1))
    }
}

/// What to send and when.
pub struct Schedule {
    pub start: Instant,
    length: Duration,
    sent: [u32; 3],
    /// How late each message was taken: a sign of a busy machine or a busy sender.
    pub late: Vec<Duration>,
}
impl Schedule {
    pub fn new(start: Instant, length: Duration) -> Self {
        Self {
            start,
            length,
            sent: [0; 3],
            late: Vec::new(),
        }
    }
    fn earliest(&self) -> (Duration, usize) {
        let at = |i: usize| (TIMED[i].every() * self.sent[i], i);
        at(0).min(at(1)).min(at(2))
    }
    /// When the next message is due.
    pub fn next(&self) -> Option<Instant> {
        let (at, _) = self.earliest();
        (at < self.length).then(|| self.start + at)
    }
    /// Build the next message if it is due.
    pub fn take(&mut self) -> Option<(Kind, Instant, Vec<u8>)> {
        let due = self.next()?;
        let late = Instant::now().checked_duration_since(due)?;
        self.late.push(late);
        let (_, i) = self.earliest();
        let (kind, number) = (TIMED[i], self.sent[i]);
        self.sent[i] += 1;
        let mut m = vec![kind as u8; kind.len(number)];
        m[1..5].copy_from_slice(&number.to_be_bytes());
        let len = m.len() as u32;
        m[13..HEADER].copy_from_slice(&len.to_be_bytes());
        Some((kind, due, m))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn ages_loss_and_staleness_come_out_as_arranged() {
        let log = Log::default();
        let span = Span {
            from: 1000 * MS,
            to: 3000 * MS,
        };
        log.start(span);
        let every = Kind::Input.every();
        // Every message takes 30 ms, and one in four is lost.
        for n in (0..100).filter(|n| n % 4 != 3) {
            log.record(Kind::Input, n, every * n + 30 * MS);
        }
        let ages = log.ages(Kind::Input);
        assert_eq!(ages.percentile(0.5), 30 * MS);
        assert_eq!(ages.lost(), 10);
        assert_eq!(ages.in_time(30 * MS), 75.0);
        assert_eq!(log.missing(Kind::Input, 3000 * MS), 15);
        // The newest state is up to 30 + 50 ms old, and 50 ms more after a loss.
        let state = log.state_ages(Kind::Input);
        assert_eq!(state.percentile(0.0), 30 * MS);
        assert_eq!(state.percentile(1.0), 129 * MS);
    }
}
