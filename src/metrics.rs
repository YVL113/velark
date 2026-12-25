use std::time::Duration;
#[derive(Debug, Copy, Clone, Default)]
pub struct Path {
    pub rtt: Duration,
    pub mtu: u16,
    pub congestion_window: u64,
    pub sent_packets: u64,
    pub lost_packets: u64,
    pub udp_sent_bytes: u64,
    pub udp_received_bytes: u64,
}
impl Path {
    pub fn snapshot(conn: &quinn::Connection) -> Self {
        let stats = conn.stats();
        let path = stats.path;
        Self {
            rtt: path.rtt,
            mtu: path.current_mtu,
            congestion_window: path.cwnd,
            sent_packets: path.sent_packets,
            lost_packets: path.lost_packets,
            udp_sent_bytes: stats.udp_tx.bytes,
            udp_received_bytes: stats.udp_rx.bytes,
        }
    }
}
#[derive(Debug, Default, Copy, Clone)]
pub struct Delivery {
    pub forbidden: u64,
    pub accepted: u64,
    pub bytes: u64,
    pub stale: u64,
    pub malformed: u64,
}
impl Delivery {
    pub fn observe(&mut self, event: &crate::session::Event) {
        use crate::session::Event;
        let count = match event {
            Event::Forbidden => &mut self.forbidden,
            Event::Data(m) => {
                self.bytes = self.bytes.saturating_add(m.payload.len() as u64);
                &mut self.accepted
            }
            Event::Malformed(_) => &mut self.malformed,
            Event::Stale => &mut self.stale,
        };
        *count = count.saturating_add(1)
    }
}
impl Delivery {
    pub fn bytes_per_second_since(self, earlier: Self, elapsed: Duration) -> Option<f64> {
        let delta = self.bytes.checked_sub(earlier.bytes)?;
        (!elapsed.is_zero()).then_some(delta as f64 / elapsed.as_secs_f64())
    }
}
pub struct Latencies {
    values: std::collections::VecDeque<Duration>,
    limit: usize,
}
#[derive(Debug, Clone, Copy)]
pub struct Percentiles {
    pub samples: usize,
    pub p50: Duration,
    pub p95: Duration,
    pub p99: Duration,
}
impl Latencies {
    pub fn new(limit: usize) -> Self {
        Self {
            values: Default::default(),
            limit,
        }
    }
    pub fn record(&mut self, d: Duration) {
        if self.limit == 0 {
            return;
        }
        if self.values.len() == self.limit {
            self.values.pop_front();
        }
        self.values.push_back(d)
    }
    pub fn report(&self) -> Option<Percentiles> {
        let mut v: Vec<_> = self.values.iter().copied().collect();
        let samples = v.len();
        if samples == 0 {
            return None;
        }
        v.sort_unstable();
        let rank = |p: u128| v[((samples as u128 * p).div_ceil(100) - 1) as usize];
        Some(Percentiles {
            samples,
            p50: rank(50),
            p95: rank(95),
            p99: rank(99),
        })
    }
}
#[derive(Default)]
pub struct Jitter(f64);
impl Jitter {
    /// Supply consecutive intervals for the same ordered source.
    pub fn observe(&mut self, source_gap: Duration, arrival_gap: Duration) -> Duration {
        let diff = source_gap.abs_diff(arrival_gap).as_secs_f64();
        self.0 += (diff - self.0) / 16.0;
        Duration::try_from_secs_f64(self.0).unwrap_or(Duration::MAX)
    }
}
#[derive(Default)]
pub struct Gaps {
    last: Option<u32>,
    skipped: u64,
}
impl Gaps {
    pub fn observe(&mut self, n: u32) -> u64 {
        if let Some(last) = self.last {
            let d = n.wrapping_sub(last);
            if d == 0 || d >= 1 << 31 {
                return self.skipped;
            }
            self.skipped = self.skipped.saturating_add((d - 1) as u64);
        }
        self.last = Some(n);
        self.skipped
    }
}
#[derive(Debug, Clone, Copy, Default)]
pub struct Admissions {
    pub queued: u64,
    pub full: u64,
    pub replaced: u64,
    pub expired: u64,
}
impl Admissions {
    pub fn observe(&mut self, result: crate::queue::Admission) {
        use crate::queue::Admission::*;
        let n = match result {
            Queued => &mut self.queued,
            Full => &mut self.full,
            Replaced => &mut self.replaced,
            Expired => &mut self.expired,
        };
        *n = n.saturating_add(1)
    }
}
#[derive(Default)]
pub struct Deadlines {
    total: u64,
    missed: u64,
}
impl Deadlines {
    pub fn record(&mut self, elapsed: Option<Duration>, budget: Duration) {
        self.total = self.total.saturating_add(1);
        if elapsed.is_none_or(|d| d >= budget) {
            self.missed = self.missed.saturating_add(1)
        }
    }
    pub fn miss_fraction(&self) -> Option<f64> {
        (self.total > 0).then_some(self.missed as f64 / self.total as f64)
    }
}
