//! Protects small messages with sums over several packets, a sliding-window erasure code.
//!
//! A copy of a message repairs only that message. A sum over the small frames of the last
//! few packets has the size of the largest and repairs whichever one was lost, so one sum
//! does the work of many copies. Sums ride in packets that leave anyway. One leaves on its
//! own only for a message that must not wait for the next packet.
//!
//! Which frames belong to a sum follows from the packets themselves: every whole message or
//! segment of at most [`MAX_SMALL`] bytes, in order, up to [`MAX_COVERED`] bytes together.
//! This is not cryptography. Both the sums and the packets were authenticated.
use crate::{
    fec::{INVERSE, Sum, mul, xor},
    time::{Duration, Instant},
    wire::{Ack, F_REPAIR, MAX_COVERED, MAX_SUM, Repair, Writer},
};
use std::collections::VecDeque;

/// Packets that one sum covers at most. The mask limits how far apart they may be.
pub(crate) const COVERED: usize = 16;
/// Bits in the mask of a sum.
const REACHED: u64 = 64;
/// Sums owed at most, so that a pause of sending does not lead to a burst of them.
const MAX_DEBT: f32 = 4.0;
/// Sums in one packet at most.
pub(crate) const MOST: usize = 3;
/// Packets with small frames a receiver keeps, and how many numbers it looks back.
const KEPT: usize = 64;
const REACH: u64 = 320;
/// Sums with several unknowns a receiver keeps.
const MAX_ROWS: usize = 16;
/// Unknown packets per sum. An honest sender rarely gets near this.
const MAX_TERMS: usize = 32;
const SPARE: usize = 16;

/// Factor of packet `pn` in the sum `row`, an entry of a Cauchy matrix. Any 128 rows and
/// 128 consecutive packets have distinct indices.
fn factor(row: u8, pn: u64) -> u8 {
    INVERSE[usize::from((0x80 | row) ^ (pn as u8 & 0x7f))]
}
/// `x` times the factor whose bits are given as masks. Every byte takes the same steps, so the
/// compiler can do many at once, which a table does not allow.
#[inline(always)]
fn times(mut x: u8, bits: &[u8; 8]) -> u8 {
    let mut product = 0;
    for bit in bits {
        product ^= x & bit;
        x = (x << 1) ^ ((x >> 7).wrapping_neg() & 0x1d);
    }
    product
}
fn masks(factor: u8) -> [u8; 8] {
    std::array::from_fn(|i| (factor >> i & 1).wrapping_neg())
}
fn add_times(out: &mut [u8], bits: &[u8; 8], input: &[u8]) {
    for (o, i) in out.iter_mut().zip(input) {
        *o ^= times(*i, bits);
    }
}
fn scale(data: &mut [u8], factor: u8) {
    let bits = masks(factor);
    data.iter_mut().for_each(|b| *b = times(*b, &bits));
}
/// Add `input` times a factor, given as masks, to `out`, which grows to hold it.
fn add_scaled(out: &mut Vec<u8>, bits: &[u8; 8], input: &[u8]) {
    if out.len() < input.len() {
        out.resize(input.len(), 0);
    }
    add_times(out, bits, input);
}

/// What a channel wants for its small messages on the present path.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Cover {
    /// Sums within a moment, sent alone if need be.
    pub prompts: u8,
    /// Sums per packet with small frames.
    pub rate: f32,
    /// How long after sending it a sum can still help.
    pub useful: Duration,
    /// A newer message replaces it.
    pub latest: Option<u8>,
}
impl Cover {
    pub fn wanted(&self) -> bool {
        self.prompts > 0 || self.rate > 0.0
    }
}

/// The small frames of a packet that was sent.
struct Source {
    pn: u64,
    until: Instant,
    /// Sums still wanted soon, and the time to wait for one after `last`, when the packet or a
    /// sum over it left.
    prompts: u8,
    pause: Duration,
    last: Instant,
    /// When a sum over this packet leaves on its own.
    due: Instant,
    latest: Option<u8>,
    rate: f32,
    data: Vec<u8>,
}

/// Sending side.
pub(crate) struct Shield {
    kept: VecDeque<Source>,
    spare: Vec<Vec<u8>>,
    /// Small frames of the packet being written, and what their channels want.
    staged: Vec<u8>,
    cover: Cover,
    messages: u8,
    row: u8,
    /// Sums owed.
    debt: f32,
    /// When the last packet with small frames left, and the last sum over all of them.
    sent_at: Instant,
    added_at: Instant,
    /// If packets without small frames leave in between, the time to wait after both. A
    /// burst of loss should not take a sum as well, and then it need not wait for a packet
    /// with room.
    apart: Option<Duration>,
    /// No sum may leave alone before this.
    not_before: Instant,
    /// Pause before a sum that leaves on its own. It lets the end of a burst of loss pass.
    gap: Duration,
}
impl Shield {
    pub fn new(now: Instant) -> Self {
        Self {
            kept: VecDeque::new(),
            spare: vec![],
            staged: vec![],
            cover: Cover::default(),
            messages: 0,
            row: 0,
            debt: 0.0,
            sent_at: now,
            added_at: now,
            apart: None,
            not_before: now,
            gap: Duration::ZERO,
        }
    }
    /// Any packet in need of sums.
    pub fn active(&self) -> bool {
        !self.kept.is_empty()
    }
    pub fn adapt(&mut self, gap: Duration, apart: Option<Duration>) {
        self.apart = apart;
        self.gap = gap;
    }
    pub fn begin(&mut self) {
        self.staged.clear();
        self.cover = Cover::default();
        self.messages = 0;
    }
    /// Bytes of small frames that the sum over the packet being written can still take.
    pub fn room(&self) -> usize {
        MAX_COVERED - self.staged.len()
    }
    /// The packet being written holds this small frame.
    pub fn stage(&mut self, frame: &[u8], cover: &Cover) -> bool {
        if self.staged.len() + frame.len() > MAX_COVERED {
            return false;
        }
        self.staged.extend_from_slice(frame);
        self.messages += 1;
        self.cover = Cover {
            prompts: self.cover.prompts.max(cover.prompts),
            rate: self.cover.rate.max(cover.rate),
            useful: self.cover.useful.max(cover.useful),
            latest: cover.latest,
        };
        true
    }
    /// The packet left with this number.
    pub fn sent(&mut self, now: Instant, pn: u64) {
        if self.staged.is_empty() || !self.cover.wanted() {
            return;
        }
        let latest = self.cover.latest.filter(|_| self.messages == 1);
        if latest.is_some() {
            self.kept.retain(|s| s.latest != latest);
        }
        if self.kept.len() == COVERED
            && let Some(old) = self.kept.pop_front()
        {
            self.recycle(old.data);
        }
        let rate = |s: &Source| s.rate;
        let rate = self.kept.iter().map(rate).fold(self.cover.rate, f32::max);
        if rate > 0.0 {
            self.debt = (self.debt + rate).min(MAX_DEBT);
        }
        self.sent_at = now;
        let mut data = self.spare.pop().unwrap_or_default();
        std::mem::swap(&mut data, &mut self.staged);
        let prompts = self.cover.prompts;
        // If nothing else leaves for a while, a sum goes out alone.
        let due = match prompts {
            0 => self.cover.useful / 2,
            _ => self.gap,
        };
        self.kept.push_back(Source {
            pn,
            last: now,
            until: now + self.cover.useful,
            prompts,
            rate: self.cover.rate,
            pause: self.gap,
            due: now + due,
            latest,
            data,
        });
    }
    fn recycle(&mut self, data: Vec<u8>) {
        if self.spare.len() < SPARE {
            self.spare.push(data);
        }
    }
    fn settle(&mut self, over: impl Fn(&Source) -> bool) {
        let mut i = 0;
        while i < self.kept.len() {
            if over(&self.kept[i]) {
                if let Some(s) = self.kept.remove(i) {
                    self.recycle(s.data);
                }
            } else {
                i += 1;
            }
        }
        if self.kept.is_empty() {
            self.debt = 0.0;
        }
    }
    pub fn acked(&mut self, ack: &Ack) {
        self.settle(|s| ack.covers(s.pn));
    }
    pub fn rebuilt(&mut self, pn: u64) {
        self.settle(|s| s.pn == pn);
    }
    /// The peer is reached another way.
    pub fn clear(&mut self) {
        self.settle(|_| true);
        self.adapt(Duration::ZERO, None);
    }

    /// When a sum should leave even if no other packet does.
    pub fn due(&self) -> Instant {
        let Some(due) = self.kept.iter().map(|s| s.due).min() else {
            return Instant::FAR;
        };
        let due = match self.apart {
            Some(apart) if self.debt >= 1.0 => due.min(self.sent_at.max(self.added_at) + apart),
            _ => due,
        };
        due.max(self.not_before)
    }
    /// Nothing may leave now. Try again in a moment, or never if that is too late.
    pub fn postpone(&mut self, now: Instant) {
        self.not_before = now + self.gap.max(Duration::from_millis(1));
        self.settle(|s| s.until <= now);
    }

    /// Write the sums that are owed into packet `pn`, using at most `room` bytes. With
    /// `alone` the packet exists only for them. Returns the bytes written.
    pub fn write(
        &mut self,
        now: Instant,
        pn: u64,
        alone: bool,
        room: usize,
        w: &mut Writer<'_>,
    ) -> usize {
        self.settle(|s| s.until <= now);
        let from = w.at;
        for _ in 0..MOST {
            // A copy next to its original would be lost together with it.
            let ready =
                |s: &Source| s.prompts > 0 && now.saturating_duration_since(s.last) >= s.pause / 2;
            let overdue = alone && self.kept.iter().any(|s| s.prompts == 0 && s.due <= now);
            let apart = self.apart.unwrap_or_default();
            let since = |at| now.saturating_duration_since(at) >= apart;
            let owed = self.debt >= 1.0 && since(self.sent_at) && since(self.added_at);
            let full = owed || overdue;
            if !full && !self.kept.iter().any(ready) {
                break;
            }
            let room = room.saturating_sub(w.at - from);
            let Some(newest) = self.write_sum(pn, w, room, |s| full || ready(s)) else {
                break;
            };
            for s in &mut self.kept {
                if !(full || ready(s)) || newest - s.pn >= REACHED {
                    continue;
                }
                if ready(s) {
                    s.prompts -= 1;
                    s.last = now;
                    s.pause = s.pause * 2;
                    s.due = now + s.pause;
                }
                if s.prompts == 0 {
                    s.due = Instant::FAR;
                }
            }
            if full {
                self.debt = (self.debt - 1.0).max(0.0);
                self.added_at = now;
            }
        }
        w.at - from
    }
    /// Returns the newest packet covered. Those [`REACHED`] or more before it are not.
    fn write_sum(
        &mut self,
        pn: u64,
        w: &mut Writer<'_>,
        room: usize,
        covers: impl Fn(&Source) -> bool,
    ) -> Option<u64> {
        let newest = self.kept.iter().filter(|s| covers(s)).map(|s| s.pn).max()?;
        let (mut mask, mut len) = (0u64, 0);
        let within = |s: &&Source| covers(s) && newest - s.pn < REACHED;
        for s in self.kept.iter().filter(within) {
            mask |= 1 << (newest - s.pn);
            len = len.max(2 + s.data.len());
        }
        let back = u8::try_from(pn - newest).ok()?;
        if back == 0 || Repair::head_len(mask, len) + len > room {
            return None;
        }
        self.row = (self.row + 1) & 0x7f;
        Repair::write_head(self.row, back, mask, len, w);
        let start = w.at;
        let mut sum = Frames::new();
        for s in self.kept.iter().filter(within) {
            sum.add(factor(self.row, s.pn), &s.data);
        }
        sum.write(&mut w.buf[start..start + len]);
        w.at += len;
        Some(newest)
    }
}
#[cfg(test)]
/// Add the frames of one packet, preceded by their length.
fn add_source(out: &mut [u8], factor: u8, data: &[u8]) {
    let [a, b] = (data.len() as u16).to_be_bytes();
    out[0] ^= mul(factor, a);
    out[1] ^= mul(factor, b);
    add_times(&mut out[2..], &masks(factor), data);
}

/// Frames of several packets times their factors, each preceded by its length. Costs little
/// more for many packets than for one.
struct Frames {
    len: [u8; 2],
    data: Sum<MAX_COVERED>,
    longest: usize,
}
impl Frames {
    fn new() -> Self {
        Self {
            len: [0; 2],
            data: Sum::new(),
            longest: 0,
        }
    }
    fn add(&mut self, factor: u8, data: &[u8]) {
        let len = (data.len() as u16).to_be_bytes();
        add_times(&mut self.len, &masks(factor), &len);
        self.data.add(factor, data);
        self.longest = self.longest.max(data.len());
    }
    /// Add all of it to `out`, which grows to hold it.
    fn add_to(&self, out: &mut Vec<u8>) {
        let mut all = [0; MAX_SUM];
        let all = &mut all[..2 + self.longest];
        self.write(all);
        out.resize(out.len().max(all.len()), 0);
        xor(out, all);
    }
    /// Write to `out`, which has room for the longest.
    fn write(&self, out: &mut [u8]) {
        let (len, data) = out.split_at_mut(2);
        len.copy_from_slice(&self.len);
        self.data.finish(data);
    }
}

/// A sum with what is known taken out: factors of the packets still missing, newest first, of
/// which the first is 1, and the rest of the sum.
struct Row {
    terms: Vec<(u64, u8)>,
    data: Vec<u8>,
}
impl Row {
    fn factor(&self, pn: u64) -> u8 {
        let term = self.terms.iter().find(|t| t.0 == pn);
        term.map_or(0, |t| t.1)
    }
    /// Subtract `other` as often as it takes to remove packet `pn`. Both are in order, so one
    /// pass does it. `spare` is any vector, whose room the next call can use again.
    fn eliminate(&mut self, pn: u64, other: &Row, spare: &mut Vec<(u64, u8)>) {
        let factor = self.factor(pn);
        if factor == 0 {
            return;
        }
        let bits = masks(mul(factor, INVERSE[usize::from(other.factor(pn))]));
        spare.clear();
        let mut mine = &self.terms[..];
        for &(pn, factor) in &other.terms {
            while let [t, rest @ ..] = mine
                && t.0 > pn
            {
                spare.push(*t);
                mine = rest;
            }
            let mut sum = times(factor, &bits);
            if let [t, rest @ ..] = mine
                && t.0 == pn
            {
                sum ^= t.1;
                mine = rest;
            }
            if sum != 0 {
                spare.push((pn, sum));
            }
        }
        spare.extend_from_slice(mine);
        std::mem::swap(&mut self.terms, spare);
        add_scaled(&mut self.data, &bits, &other.data);
    }
}

/// Receiving side. Holds nothing until the first sum arrives.
#[derive(Default)]
pub(crate) struct Rebuild {
    on: bool,
    /// Small frames of recent packets, received or rebuilt, by packet number.
    known: VecDeque<(u64, Vec<u8>)>,
    /// No row contains the first packet of another one.
    rows: Vec<Row>,
    /// The newest packet that was rebuilt, and a bitmap of it and those before.
    report: Option<(u64, u16)>,
    pub count: u64,
}
impl Rebuild {
    pub fn on(&self) -> bool {
        self.on
    }
    /// The rebuilt packets worth mentioning next to an acknowledgement up to `next`.
    pub fn report(&self, next: u64) -> Option<(u16, u16)> {
        let (newest, mask) = self.report?;
        (newest + 32 > next).then_some((newest as u16, mask))
    }
    fn note(&mut self, pn: u64) {
        self.count += 1;
        self.report = Some(match self.report {
            None => (pn, 1),
            Some((newest, mask)) if pn > newest => {
                let shift = u32::try_from(pn - newest).unwrap_or(u32::MAX);
                (pn, mask.checked_shl(shift).unwrap_or(0) | 1)
            }
            Some((newest, mask)) => {
                let shift = u32::try_from(newest - pn).unwrap_or(u32::MAX);
                (newest, mask | 1u16.checked_shl(shift).unwrap_or(0))
            }
        });
    }
    fn learn(&mut self, pn: u64, data: Vec<u8>) {
        let newest = self.known.back().map_or(0, |k| k.0);
        let at = match newest < pn {
            true => self.known.len(),
            false => self.known.partition_point(|k| k.0 < pn),
        };
        self.known.insert(at, (pn, data));
        while self.known.len() > KEPT
            || (self.known.front()).is_some_and(|k| k.0 + REACH < newest.max(pn))
        {
            self.known.pop_front();
        }
    }
    fn find(&self, pn: u64) -> Option<&Vec<u8>> {
        let i = self.known.binary_search_by_key(&pn, |k| k.0).ok()?;
        Some(&self.known[i].1)
    }

    /// A packet arrived whose small frames are `data`. `rebuilt` receives packets this reveals.
    pub fn arrived(&mut self, pn: u64, data: &[u8], rebuilt: impl FnMut(&[u8])) {
        if self.find(pn).is_some() {
            return; // Rebuilt before it came.
        }
        self.learn(pn, data.to_vec());
        let (with, rest) = std::mem::take(&mut self.rows)
            .into_iter()
            .partition(|r| r.factor(pn) != 0);
        self.rows = rest;
        for row in with {
            self.add(row);
        }
        self.solve(rebuilt);
    }
    /// A sum arrived in packet `pn`. `missing` tells whether a packet never came. Returns
    /// false if the peer made no sense.
    pub fn sum(
        &mut self,
        pn: u64,
        sum: &Repair<'_>,
        missing: impl Fn(u64) -> bool,
        rebuilt: impl FnMut(&[u8]),
    ) -> bool {
        self.on = true;
        let covered = sum.mask.count_ones() as usize;
        let oldest = u64::from(sum.back) + u64::from(sum.mask.checked_ilog2().unwrap_or(0));
        if covered > COVERED || oldest > pn {
            return false;
        }
        let newest = pn - u64::from(sum.back);
        let (mut terms, mut lost) = (Vec::with_capacity(covered), false);
        for i in (0..64).filter(|i| sum.mask >> i & 1 == 1) {
            let pn = newest - i;
            if self.find(pn).is_none() {
                if !missing(pn) {
                    return true; // It came before sums did, or is too old. Not worth more.
                }
                lost = true;
            }
            terms.push((pn, factor(sum.row, pn)));
        }
        if lost {
            self.add(Row {
                terms,
                data: sum.sum.to_vec(),
            });
            self.solve(rebuilt);
        }
        true
    }
    /// Take what is known out of a row and add it, unless it says nothing new.
    fn add(&mut self, mut row: Row) {
        let mut spare = Vec::with_capacity(MAX_TERMS);
        let mut terms = std::mem::take(&mut row.terms);
        let mut known = Frames::new();
        terms.retain(|(pn, factor)| match self.find(*pn) {
            None => true,
            Some(data) => {
                known.add(*factor, data);
                false
            }
        });
        if known.longest > 0 || known.len != [0; 2] {
            known.add_to(&mut row.data);
        }
        row.terms = terms;
        for other in &self.rows {
            row.eliminate(other.terms[0].0, other, &mut spare);
        }
        // The newest one leads, so what a row gains from another is never ahead of its first.
        debug_assert!(row.terms.is_sorted_by(|a, b| a.0 > b.0));
        let Some(&(pivot, first)) = row.terms.first() else {
            return;
        };
        if row.terms.len() > MAX_TERMS {
            return;
        }
        let inverse = INVERSE[usize::from(first)];
        scale(&mut row.data, inverse);
        let bits = masks(inverse);
        for t in &mut row.terms {
            t.1 = times(t.1, &bits);
        }
        for other in &mut self.rows {
            other.eliminate(pivot, &row, &mut spare);
        }
        self.rows.retain(|r| r.terms.len() <= MAX_TERMS);
        if self.rows.len() == MAX_ROWS {
            // The oldest has waited longest in vain.
            let oldest = (0..MAX_ROWS).min_by_key(|&i| self.rows[i].terms[0].0);
            self.rows.swap_remove(oldest.unwrap_or(0));
        }
        self.rows.push(row);
    }
    /// Hand out every packet that is the only unknown of a row.
    fn solve(&mut self, mut rebuilt: impl FnMut(&[u8])) {
        while let Some(i) = self.rows.iter().position(|r| r.terms.len() == 1) {
            let Row { terms, mut data } = self.rows.swap_remove(i);
            let pn = terms[0].0;
            let len = usize::from(u16::from_be_bytes([data[0], data[1]]));
            if 2 + len > data.len() {
                continue; // The peer made no sense, but only its own message is lost.
            }
            data.truncate(2 + len);
            data.drain(..2);
            rebuilt(&data);
            self.note(pn);
            self.learn(pn, data);
        }
        let newest = self.known.back().map_or(0, |k| k.0);
        (self.rows).retain(|r| r.terms.iter().all(|t| t.0 + REACH >= newest));
    }
    /// Bytes held, for the tests.
    #[cfg(test)]
    pub fn held(&self) -> usize {
        let known: usize = self.known.iter().map(|k| k.1.len()).sum();
        known + self.rows.iter().map(|r| r.data.len()).sum::<usize>()
    }
}
const _: () = assert!(MAX_SUM < 1 << 15 && F_REPAIR == 7);

#[cfg(any(test, fuzzing))]
impl Shield {
    pub fn check(&self) {
        assert!(self.kept.len() <= COVERED && self.spare.len() <= SPARE);
        assert!((0.0..=MAX_DEBT).contains(&self.debt));
    }
}
#[cfg(any(test, fuzzing))]
impl Rebuild {
    pub fn check(&self) {
        assert!(self.known.len() <= KEPT && self.rows.len() <= MAX_ROWS);
        assert!(self.known.iter().all(|k| k.1.len() <= MAX_SUM));
        assert!(self.rows.iter().all(|r| r.data.len() <= MAX_SUM));
    }
}
/// A sum over packet `pn` alone, which hands `frames` to a receiver that misses it.
#[cfg(test)]
pub(crate) fn forged_sum(row: u8, pn: u64, back: u8, frames: &[u8], w: &mut Writer<'_>) {
    let len = 2 + frames.len();
    if len > MAX_SUM || w.room() < 16 + len {
        return;
    }
    Repair::write_head(row, back, 1, len, w);
    let start = w.at;
    w.buf[start..start + len].fill(0);
    w.at += len;
    add_source(&mut w.buf[start..start + len], factor(row, pn), frames);
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::wire::{Frame, MAX_DATAGRAM, Reader, read_frame};

    const MS: Duration = Duration::from_millis(1);

    /// Deterministic random numbers, xorshift64.
    struct Dice(u64);
    impl Dice {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn chance(&mut self, p: f64) -> bool {
            (self.next() >> 11) as f64 / ((1u64 << 53) as f64) < p
        }
    }

    /// Both ends, with one packet of small frames per step.
    struct Pair {
        now: Instant,
        shield: Shield,
        rebuild: Rebuild,
        lost: std::collections::HashSet<u64>,
        got: Vec<Vec<u8>>,
    }
    impl Pair {
        fn new() -> Self {
            Self {
                now: Instant::now(),
                shield: Shield::new(Instant::now()),
                rebuild: Rebuild {
                    on: true,
                    ..Rebuild::default()
                },
                lost: Default::default(),
                got: vec![],
            }
        }
        /// Send packet `pn` with `frames`, preceded by the sums that are due.
        fn step(&mut self, pn: u64, frames: &[u8], cover: &Cover, arrives: bool) -> usize {
            let mut buf = [0; MAX_DATAGRAM];
            let mut w = Writer {
                buf: &mut buf,
                at: 0,
                end: MAX_DATAGRAM,
            };
            let room = w.room();
            let n = (self.shield).write(self.now, pn, frames.is_empty(), room, &mut w);
            if !frames.is_empty() {
                self.shield.begin();
                assert!(self.shield.stage(frames, cover));
                self.shield.sent(self.now, pn);
            }
            if !arrives {
                self.lost.insert(pn);
                return n;
            }
            let mut r = Reader(&buf[..n]);
            while !r.0.is_empty() {
                let Some(Frame::Repair(sum)) = read_frame(&mut r) else {
                    panic!("not a sum");
                };
                let (lost, got) = (&self.lost, &mut self.got);
                let missing = |pn| lost.contains(&pn);
                assert!((self.rebuild).sum(pn, &sum, missing, |m| got.push(m.to_vec())));
            }
            if !frames.is_empty() {
                self.rebuild
                    .arrived(pn, frames, |m| self.got.push(m.to_vec()));
            }
            n
        }
    }
    fn message(pn: u64) -> Vec<u8> {
        let len = 9 + (pn * 37 % 200) as usize;
        let mut m = pn.to_be_bytes().to_vec();
        m.extend((8..len).map(|i| (pn as usize * 31 + i * 7) as u8));
        m
    }
    fn rate(rate: f32) -> Cover {
        Cover {
            rate,
            useful: MS * 10_000,
            ..Cover::default()
        }
    }

    /// Compare a prediction of how often repair comes too late with what really happens.
    pub(crate) fn compare_with(predict: impl Fn(f64, f64, f64, usize) -> f64) {
        for (loss, again, rate_, packets) in [
            (0.05, 0.05, 0.5, 6),
            (0.05, 0.05, 1.0, 3),
            (0.2, 0.2, 0.5, 8),
            (0.2, 0.2, 1.0, 6),
            (0.1, 0.6, 1.0, 5),
            (0.05, 0.5, 2.0, 4),
        ] {
            const COUNT: u64 = 60_000;
            let mut dice = Dice(0x9e37_79b9_7f4a_7c15);
            let mut pair = Pair::new();
            let cover = rate(rate_ as f32);
            let enter = loss * (1.0 - again) / (1.0 - loss);
            let (mut last, mut late) = (false, 0);
            let mut waiting = VecDeque::new();
            for pn in 0..COUNT {
                last = dice.chance(if last { again } else { enter });
                pair.step(pn, &message(pn), &cover, !last);
                if last {
                    waiting.push_back(pn);
                }
                for m in pair.got.drain(..) {
                    let pn = u64::from_be_bytes(m[..8].try_into().unwrap());
                    assert_eq!(m, message(pn));
                    waiting.retain(|w| *w != pn);
                }
                while waiting.front().is_some_and(|w| w + packets as u64 <= pn) {
                    waiting.pop_front();
                    late += 1;
                }
            }
            let (real, planned) = (
                f64::from(late) / COUNT as f64,
                predict(loss, again, rate_, packets),
            );
            assert!(
                (real / 1.6..real * 1.6 + 2e-4).contains(&planned),
                "{loss} {again} {rate_} {packets}: {real} against {planned}"
            );
        }
    }

    #[test]
    fn many_bytes_at_once_are_multiplied_as_one() {
        let all: Vec<u8> = (0..=255).collect();
        for factor in 0..=255 {
            let right: Vec<u8> = all.iter().map(|b| mul(factor, *b)).collect();
            let mut out = all.clone();
            scale(&mut out, factor);
            assert_eq!(out, right);
            let mut out = vec![0x5a; 256];
            add_times(&mut out, &masks(factor), &all);
            assert!(out.iter().zip(&right).all(|(o, r)| *o == 0x5a ^ r));
        }
    }

    /// Sums of any shape, as a peer may choose them, that share what they miss.
    #[test]
    fn rows_stay_in_order_and_reduced() {
        let mut dice = Dice(77);
        for _ in 0..200 {
            let packets: Vec<Vec<u8>> = (0..40)
                .map(|_| (0..dice.next() % 20).map(|_| dice.next() as u8).collect())
                .collect();
            let mut r = Rebuild::default();
            let mut got = vec![];
            for n in 0..60u8 {
                let mask = (dice.next() & dice.next() & 0xff_ffff) | 1;
                let mut data = vec![0; 22];
                for pn in (0..40).filter(|pn| 39 - pn < 64 && mask >> (39 - pn) & 1 == 1) {
                    add_source(&mut data, factor(n, pn), &packets[pn as usize]);
                }
                let sum = Repair {
                    row: n,
                    back: 1,
                    mask,
                    sum: &data,
                };
                if mask.count_ones() as usize <= COVERED {
                    assert!(r.sum(40, &sum, |_| true, |m| got.push(m.to_vec())));
                }
                if n % 8 == 7 {
                    let pn = 39 - dice.next() % 24;
                    r.arrived(pn, &packets[pn as usize], |m| got.push(m.to_vec()));
                }
                for (i, row) in r.rows.iter().enumerate() {
                    assert!(row.terms.is_sorted_by(|a, b| a.0 > b.0));
                    let (pivot, first) = row.terms[0];
                    assert_eq!(first, 1);
                    let others = r.rows.iter().enumerate().filter(|(j, _)| *j != i);
                    assert!(others.into_iter().all(|(_, o)| o.factor(pivot) == 0));
                }
            }
            assert!(got.len() > 10, "{}", got.len());
            assert!(got.iter().all(|m| packets.contains(m)));
        }
    }

    #[test]
    fn sums_rebuild_any_losses_they_outnumber() {
        for lost in 1..=5u64 {
            for shift in 0..40 {
                let mut pair = Pair::new();
                let cover = rate(0.01);
                for pn in shift..shift + 8 {
                    let arrives = (pn * 5 + shift) % 8 >= lost;
                    pair.step(pn, &message(pn), &cover, arrives);
                }
                let losses = pair.lost.len();
                for i in 0..losses as u64 {
                    assert!(pair.got.is_empty());
                    pair.shield.debt = 1.0;
                    pair.step(shift + 8 + i, &[], &cover, true);
                }
                assert_eq!(pair.got.len(), losses);
                for m in &pair.got {
                    let pn = u64::from_be_bytes(m[..8].try_into().unwrap());
                    assert!(pair.lost.contains(&pn) && *m == message(pn));
                }
                assert_eq!(pair.rebuild.count, losses as u64);
            }
        }
    }

    #[test]
    fn a_lone_message_gets_its_sums_and_no_more() {
        let mut pair = Pair::new();
        pair.shield.adapt(MS * 2, None);
        let cover = Cover {
            prompts: 2,
            useful: MS * 100,
            ..Cover::default()
        };
        pair.step(0, &message(0), &cover, false);
        assert_eq!(pair.shield.due(), pair.now + MS * 2);
        // Right next to the message a sum would share its fate.
        assert_eq!(pair.step(1, &[], &cover, true), 0);
        pair.now += MS * 2;
        assert!(pair.step(2, &[], &cover, false) > 0);
        assert_eq!(pair.shield.due(), pair.now + MS * 4);
        pair.now += MS * 4;
        pair.step(3, &[], &cover, true);
        assert_eq!(pair.got, [message(0)]);
        assert_eq!(pair.shield.due(), Instant::FAR);
        assert_eq!(pair.step(4, &[], &cover, true), 0);
        pair.now += MS * 100;
        pair.step(5, &[], &cover, true);
        assert!(!pair.shield.active());
    }

    /// The mask of a sum reaches back 64 packets. With large ones in between that is not far.
    #[test]
    fn messages_far_apart_get_sums_of_their_own() {
        let mut p = Pair::new();
        p.shield.adapt(MS, None);
        let cover = Cover {
            prompts: 1,
            useful: MS * 100,
            ..Cover::default()
        };
        p.step(0, &message(0), &cover, false);
        p.step(70, &message(70), &cover, false);
        p.now += MS;
        p.step(71, &[], &cover, true);
        p.got.sort();
        assert_eq!(p.got, [message(0), message(70)]);
    }

    #[test]
    fn acknowledged_and_replaced_messages_leave_the_sums() {
        let mut pair = Pair::new();
        let latest = Cover {
            latest: Some(3),
            ..rate(1.0)
        };
        for pn in 0..5 {
            pair.step(pn, &message(pn), &latest, true);
        }
        assert_eq!(pair.shield.kept.len(), 1);
        for pn in 5..8 {
            pair.step(pn, &message(pn), &rate(1.0), true);
        }
        assert_eq!(pair.shield.kept.len(), 4);
        pair.shield.rebuilt(6);
        assert_eq!(pair.shield.kept.len(), 3);
        let ack = Ack {
            largest: 7,
            short: false,
            delay_us: 0,
            arrived: None,
            words: std::array::from_fn(|i| if i == 0 { 0b101 } else { 0 }),
            len: 1,
        };
        pair.shield.acked(&ack);
        assert_eq!(pair.shield.kept[0].pn, 4);
        assert_eq!(pair.shield.kept.len(), 1);
    }

    #[test]
    fn hostile_sums_cost_little_and_reveal_nothing() {
        let mut dice = Dice(7);
        let mut rebuild = Rebuild::default();
        let mut buf = [0u8; MAX_SUM];
        let (mut most, mut made_up) = (0, 0);
        let mut slowest = std::time::Duration::ZERO;
        for pn in 0..50_000u64 {
            buf.iter_mut().for_each(|b| *b = dice.next() as u8);
            let mut mask = dice.next() & dice.next() & dice.next() | 1;
            if pn % 3 == 0 {
                mask &= 0xffff;
            }
            let sum = Repair {
                row: dice.next() as u8 & 0x7f,
                back: dice.next() as u8,
                mask,
                sum: &buf[..3 + dice.next() as usize % (MAX_SUM - 3)],
            };
            let begin = std::time::Instant::now();
            rebuild.sum(
                pn,
                &sum,
                |_| true,
                |m| {
                    assert!(m.len() <= MAX_COVERED);
                    made_up += 1;
                },
            );
            if pn % 5 == 0 {
                rebuild.arrived(pn, &buf[..100], |_| {});
            }
            slowest = slowest.max(begin.elapsed());
            let terms = rebuild.rows.iter().all(|r| r.terms.len() <= MAX_TERMS);
            assert!(terms);
            most = most.max(rebuild.held());
            assert!(rebuild.rows.len() <= MAX_ROWS && rebuild.known.len() <= KEPT);
        }
        assert!(most <= (KEPT + MAX_ROWS) * MAX_SUM, "{most}");
        assert!(made_up > 0);
        eprintln!("slowest: {slowest:?}");
    }

    /// Write a sum in packet 1 over packet 0 alone, whose small frames would be `frames`.
    pub(crate) fn sum_of_packet_0(frames: &[u8], buf: &mut [u8; MAX_DATAGRAM]) -> usize {
        let mut w = Writer {
            buf,
            at: 0,
            end: MAX_DATAGRAM,
        };
        let len = 2 + frames.len();
        Repair::write_head(0, 1, 1, len, &mut w);
        let start = w.at;
        w.at += len;
        add_source(&mut w.buf[start..start + len], factor(0, 0), frames);
        start + len
    }
}
