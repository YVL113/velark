//! Fits a media send rate to the loss and queueing delay a sender can observe.
//!
//! Feed a [Controller] with [Path]
//! snapshots, then pass its rate to the encoder and to
//! [Pacer::set_rate](crate::queue::Pacer::set_rate). Use one controller per
//! connection and a new one after reconnecting. QUIC congestion control stays
//! active underneath and can hold traffic below this rate.
use crate::metrics::Path;
use std::time::{Duration, Instant};

/// Snapshots closer together than this are ignored.
pub const INTERVAL: Duration = Duration::from_millis(100);
/// Shortest wait after a cut, so that its effect shows before the next one.
const SETTLE: Duration = Duration::from_millis(200);
const SECOND: Duration = Duration::from_secs(1);
/// The lowest round trip of the last one to two periods counts as an empty path.
const BASELINE: Duration = Duration::from_secs(10);
/// Fewer packets say too little about loss.
const MIN_PACKETS: u64 = 20;
/// Loss above this cuts the rate.
const HEAVY_LOSS: f64 = 0.10;
/// Loss above this stops growth.
const LIGHT_LOSS: f64 = 0.02;
const GROWTH_PER_SECOND: f64 = 0.10;
const MIN_GROWTH: f64 = 1200.0;
const STRONGEST_CUT: f64 = 0.5;
const WEAKEST_CUT: f64 = 0.85;

/// Rates are in bytes per second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub floor: u64,
    pub ceiling: u64,
    /// Round-trip time above the baseline that counts as congestion.
    pub queue_delay: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Held,
    Raised,
    Lowered,
}

#[derive(Debug)]
struct Baseline {
    previous: Option<Duration>,
    current: Duration,
    since: Instant,
}
impl Baseline {
    fn observe(&mut self, rtt: Duration, now: Instant) -> Duration {
        if now.saturating_duration_since(self.since) >= BASELINE {
            self.previous = Some(self.current);
            self.current = rtt;
            self.since = now;
        }
        self.current = self.current.min(rtt);
        self.previous
            .map_or(self.current, |previous| previous.min(self.current))
    }
}

#[derive(Debug)]
struct Seen {
    baseline: Baseline,
    rtt: Duration,
    at: Instant,
    /// Start of the interval over which use is counted.
    window: Path,
    window_at: Instant,
    /// Start of the interval over which loss is counted. A slow stream needs longer.
    loss_from: Path,
    loss: f64,
    used: f64,
}
impl Seen {
    fn new(path: Path, now: Instant) -> Self {
        Self {
            baseline: Baseline {
                previous: None,
                current: path.rtt,
                since: now,
            },
            rtt: path.rtt,
            at: now,
            window: path,
            window_at: now,
            loss_from: path,
            loss: 0.0,
            used: 0.0,
        }
    }

    /// Counters only go backwards when they belong to another path.
    fn restarted(&self, path: &Path) -> bool {
        path.sent_packets < self.window.sent_packets
            || path.lost_packets < self.window.lost_packets
            || path.udp_sent_bytes < self.window.udp_sent_bytes
    }

    /// Returns whether the loss figure is new.
    fn count(&mut self, path: Path, now: Instant) -> bool {
        let sent = path.sent_packets - self.window.sent_packets;
        let age = now.saturating_duration_since(self.window_at);
        if sent < MIN_PACKETS && age < SECOND {
            return false;
        }
        let bytes = path.udp_sent_bytes - self.window.udp_sent_bytes;
        self.used = bytes as f64 / age.as_secs_f64();
        self.window = path;
        self.window_at = now;
        let sent = path.sent_packets - self.loss_from.sent_packets;
        if sent < MIN_PACKETS {
            return false;
        }
        let lost = path.lost_packets - self.loss_from.lost_packets;
        self.loss = (lost as f64 / sent as f64).min(1.0);
        self.loss_from = path;
        true
    }
}

/// Cuts the rate on heavy loss or a growing queue, and raises it slowly while
/// the path is clear and the application uses at least half of the rate.
#[derive(Debug)]
pub struct Controller {
    limits: Limits,
    rate: f64,
    seen: Option<Seen>,
    settled: Option<Instant>,
}
impl Controller {
    /// Needs a positive floor and queue delay, and an initial rate within the limits.
    pub fn new(limits: Limits, initial: u64) -> Option<Self> {
        (limits.floor > 0
            && !limits.queue_delay.is_zero()
            && (limits.floor..=limits.ceiling).contains(&initial))
        .then_some(Self {
            limits,
            rate: initial as f64,
            seen: None,
            settled: None,
        })
    }

    pub fn bytes_per_second(&self) -> u64 {
        self.rate as u64
    }

    /// Call every [INTERVAL] or so. Calling more often does no harm.
    pub fn observe(&mut self, path: Path, now: Instant) -> Change {
        let seen = match &mut self.seen {
            Some(seen) if !seen.restarted(&path) => seen,
            _ => {
                self.seen = Some(Seen::new(path, now));
                return Change::Held;
            }
        };
        let elapsed = now.saturating_duration_since(seen.at);
        if elapsed < INTERVAL {
            return Change::Held;
        }
        let empty = seen.baseline.observe(path.rtt, now);
        let queued = path.rtt.saturating_sub(empty);
        // A shrinking queue shows that the last cut was enough.
        let draining = path.rtt < seen.rtt;
        seen.rtt = path.rtt;
        seen.at = now;
        let counted = seen.count(path, now);
        if self.settled.is_some_and(|at| now < at) {
            return Change::Held;
        }

        let target = self.limits.queue_delay;
        let heavy_loss = counted && seen.loss > HEAVY_LOSS;
        let before = self.rate;
        if heavy_loss || (queued > target && !draining) {
            let mut keep = WEAKEST_CUT;
            if heavy_loss {
                keep = keep.min(1.0 - seen.loss / 2.0);
            }
            if queued > target {
                keep = keep.min((empty + target).as_secs_f64() / path.rtt.as_secs_f64());
            }
            self.rate = (before * keep.max(STRONGEST_CUT)).max(self.limits.floor as f64);
            self.settled = now.checked_add(path.rtt.clamp(SETTLE, SECOND));
        } else if queued <= target / 2 && seen.loss <= LIGHT_LOSS && seen.used >= before / 2.0 {
            let growth = (before * GROWTH_PER_SECOND).max(MIN_GROWTH);
            let grown = before + growth * elapsed.min(SECOND).as_secs_f64();
            self.rate = grown.min(self.limits.ceiling as f64);
        }
        if self.rate > before {
            Change::Raised
        } else if self.rate < before {
            Change::Lowered
        } else {
            Change::Held
        }
    }
}
