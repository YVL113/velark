//! Channel state: numbering, cutting messages into frames and putting them together.
use std::collections::{BTreeMap, BTreeSet};

use super::client::{Bytes, number, take};
use super::repair::{self, SMALL};

/// Payload of every unreliable fragment but the last.
pub(super) const FRAGMENT: usize = 1120;
const SEGMENT: usize = 1400;
const WINDOW: u64 = 64;
const UNORDERED_REACH: u64 = 16320;
/// Unfinished messages held. The oldest is evicted.
const PARTIAL: usize = 64;

/// Channels 1 to 4 are unordered, latest, reliable and reliable without order.
/// The high nibble of a data frame names the mode, not the channel.
fn mode(channel: u8) -> Option<u8> {
    [1, 2, 3, 5]
        .get(usize::from(channel).checked_sub(1)?)
        .copied()
}

fn header(kind: u8, channel: u8, n: u32) -> Bytes {
    let mut frame = vec![kind, channel];
    frame.extend(n.to_be_bytes());
    frame
}

/// Cut one reliable segment, framed without a length, into its two halves.
pub(super) fn halves(segment: &[u8]) -> [Bytes; 2] {
    let (head, data) = segment.split_at(6);
    assert!(data.len() > FRAGMENT && data.len() <= SEGMENT);
    let (first, second) = data.split_at(data.len().div_ceil(2));
    [(0u8, first), (1, second)].map(|(which, bytes)| {
        let mut frame = head.to_vec();
        frame[0] |= 4;
        frame.push(which);
        frame.extend((data.len() as u16).to_be_bytes());
        frame.extend(bytes);
        frame
    })
}

/// What arrived of one unreliable message.
#[derive(Default)]
struct Partial {
    parts: Vec<Option<Bytes>>,
    rows: BTreeMap<u8, Bytes>,
    /// Length of the last fragment, known from parity.
    last: usize,
}

enum Part {
    Whole,
    Fragment { index: usize, count: usize },
    Parity { row: u8, count: usize, last: usize },
    Half { which: usize, total: usize },
}

#[derive(Default)]
struct Unreliable {
    /// Highest number seen, complete or not: the reference for short numbers.
    seen: u64,
    delivered: BTreeSet<u64>,
    partial: BTreeMap<u64, Partial>,
}

struct Segment {
    starts: bool,
    continues: bool,
    data: Bytes,
    delivered: bool,
}

#[derive(Default)]
struct Reliable {
    /// The first missing segment.
    wanted: u64,
    held: BTreeMap<u64, Segment>,
    /// Total length and the halves that arrived.
    halves: BTreeMap<u64, (usize, [Option<Bytes>; 2])>,
    /// The ordered message being collected.
    message: Bytes,
    /// Whether the segment before `wanted` continues.
    open: bool,
}

#[derive(Default)]
pub(super) struct Channels {
    sent: [u32; 4],
    unreliable: [Unreliable; 2],
    reliable: [Reliable; 2],
    /// Messages that needed parity.
    pub rebuilt: usize,
}

impl Channels {
    fn number(&mut self, channel: u8) -> u32 {
        let n = &mut self.sent[usize::from(channel - 1)];
        *n += 1;
        *n - 1
    }

    /// Frames of one unreliable message, one for each packet.
    pub fn fragments(&mut self, channel: u8, body: &[u8]) -> Vec<Bytes> {
        assert!((1..=2).contains(&channel));
        let kind = channel << 4;
        let n = self.number(channel);
        if body.len() <= FRAGMENT {
            return vec![[header(kind, channel, n), body.to_vec()].concat()];
        }
        let count = body.len().div_ceil(FRAGMENT) as u16;
        body.chunks(FRAGMENT)
            .enumerate()
            .map(|(i, chunk)| {
                let mut frame = header(kind | 2, channel, n);
                frame.extend((i as u16).to_be_bytes());
                frame.extend(count.to_be_bytes());
                frame.extend(chunk);
                frame
            })
            .collect()
    }

    /// A parity frame for the message whose fragments start with `first`.
    pub fn parity(first: &[u8], message: &[u8], row: u8) -> Bytes {
        assert!(first[0] & 2 != 0 && message.len() > FRAGMENT);
        let mut frame = first[..6].to_vec();
        frame[0] ^= 2 | 4;
        frame.push(row);
        frame.extend((message.len().div_ceil(FRAGMENT) as u16).to_be_bytes());
        let last = (message.len() - 1) % FRAGMENT + 1;
        frame.extend((last as u16).to_be_bytes());
        frame.extend(repair::parity(message, row));
        frame
    }

    /// Frames of one reliable message, cut into segments of `size` bytes.
    pub fn segments(&mut self, channel: u8, body: &[u8], size: usize) -> Vec<Bytes> {
        assert!((3..=4).contains(&channel) && (1..=SEGMENT).contains(&size));
        let chunks: Vec<_> = if body.is_empty() {
            vec![body]
        } else {
            body.chunks(size).collect()
        };
        let count = chunks.len();
        chunks
            .into_iter()
            .enumerate()
            .map(|(i, chunk)| {
                // Without order, `5x` starts a message and `6x` continues it.
                let mut kind = mode(channel).unwrap();
                if kind == 5 && i > 0 {
                    kind = 6;
                }
                let kind = kind << 4 | if i + 1 < count { 2 } else { 0 };
                let n = self.number(channel);
                [header(kind, channel, n), chunk.to_vec()].concat()
            })
            .collect()
    }

    /// Read one data frame and return the messages it completes, and whether sums
    /// cover the frame. `None` is a violation.
    pub fn receive(
        &mut self,
        kind: u8,
        input: &mut &[u8],
        out: &mut Vec<(u8, Bytes)>,
    ) -> Option<bool> {
        let [channel] = take(input)?;
        let reliable = channel >= 3;
        let frame_mode = if kind >> 4 == 6 { 5 } else { kind >> 4 };
        if mode(channel)? != frame_mode {
            return None;
        }
        let expected = if reliable {
            self.reliable[usize::from(channel - 3)].wanted
        } else {
            self.unreliable[usize::from(channel - 1)].seen
        };
        let short = kind & 8 != 0;
        if input.len() < if short { 2 } else { 4 } {
            return None;
        }
        let n = number(input, short, expected);
        let part = if reliable && kind & 4 != 0 {
            let [which @ 0..=1] = take(input)? else {
                return None;
            };
            let total = usize::from(u16::from_be_bytes(take(input)?));
            if !(FRAGMENT + 1..=SEGMENT).contains(&total) {
                return None;
            }
            Part::Half {
                which: which.into(),
                total,
            }
        } else if !reliable && kind & 4 != 0 {
            let [row @ 0..=63] = take(input)? else {
                return None;
            };
            let count = usize::from(u16::from_be_bytes(take(input)?));
            let last = usize::from(u16::from_be_bytes(take(input)?));
            if kind & 2 != 0 || !(2..=128).contains(&count) || !(1..=FRAGMENT).contains(&last) {
                return None;
            }
            Part::Parity { row, count, last }
        } else if !reliable && kind & 2 != 0 {
            let index = usize::from(u16::from_be_bytes(take(input)?));
            let count = usize::from(u16::from_be_bytes(take(input)?));
            if index >= count || count > 128 {
                return None;
            }
            Part::Fragment { index, count }
        } else {
            Part::Whole
        };
        let len = if kind & 1 == 0 {
            input.len()
        } else {
            let [first] = take(input)?;
            if first < 128 {
                first as usize
            } else {
                u16::from_be_bytes([first & 127, take::<1>(input)?[0]]) as usize
            }
        };
        if len > if reliable { SEGMENT } else { FRAGMENT } {
            return None;
        }
        let (bytes, rest) = input.split_at_checked(len)?;
        *input = rest;
        if matches!(part, Part::Parity { .. }) && len != FRAGMENT {
            return None;
        }
        let small = matches!(part, Part::Whole) && len <= SMALL;
        // A number that cannot be reconstructed is ignored.
        let Some(n) = n else { return Some(small) };
        if n == u64::MAX {
            return None;
        }
        if reliable {
            let half = match part {
                Part::Half { which, total } => Some((which, total)),
                _ => None,
            };
            self.segment(channel, kind, n, half, bytes, out)?;
        } else {
            self.fragment(channel, n, part, bytes, out)?;
        }
        Some(small)
    }

    fn fragment(
        &mut self,
        channel: u8,
        n: u64,
        part: Part,
        bytes: &[u8],
        out: &mut Vec<(u8, Bytes)>,
    ) -> Option<()> {
        let state = &mut self.unreliable[usize::from(channel - 1)];
        state.seen = state.seen.max(n);
        // Latest drops what is not newer than the last delivery, unordered what was
        // delivered or fell out of reach.
        let last = state.delivered.last().copied();
        let stale = if channel == 2 {
            last.is_some_and(|x| n <= x)
        } else {
            state.delivered.contains(&n) || last.is_some_and(|x| n + UNORDERED_REACH <= x)
        };
        if stale {
            return Some(());
        }
        let count = match part {
            Part::Fragment { count, .. } | Part::Parity { count, .. } => count,
            _ => 1,
        };
        if let Part::Fragment { index, .. } = part
            && index + 1 < count
            && bytes.len() != FRAGMENT
        {
            return None;
        }
        let partial = state.partial.entry(n).or_insert_with(|| Partial {
            parts: vec![None; count],
            ..Partial::default()
        });
        if partial.parts.len() != count {
            return None;
        }
        match part {
            Part::Parity { row, last, .. } => {
                partial.rows.insert(row, bytes.to_vec());
                partial.last = last;
            }
            Part::Fragment { index, .. } => {
                partial.parts[index] = Some(bytes.to_vec());
            }
            _ => partial.parts[0] = Some(bytes.to_vec()),
        }
        let gaps = partial.parts.iter().any(Option::is_none);
        if !gaps || repair::rebuild(&mut partial.parts, &partial.rows, partial.last) {
            self.rebuilt += usize::from(gaps);
            let partial = state.partial.remove(&n)?;
            let message = partial.parts.into_iter().flatten().flatten().collect();
            out.push((channel, message));
            state.delivered.insert(n);
        }
        if state.partial.len() > PARTIAL {
            state.partial.pop_first();
        }
        Some(())
    }

    fn segment(
        &mut self,
        channel: u8,
        kind: u8,
        n: u64,
        half: Option<(usize, usize)>,
        bytes: &[u8],
        out: &mut Vec<(u8, Bytes)>,
    ) -> Option<()> {
        let state = &mut self.reliable[usize::from(channel - 3)];
        if n.saturating_sub(state.wanted) >= WINDOW {
            return None;
        }
        if n < state.wanted || state.held.contains_key(&n) {
            return Some(());
        }
        let data = match half {
            None => bytes.to_vec(),
            Some((which, total)) => {
                // The first half is the longer one.
                if bytes.len() != [total.div_ceil(2), total / 2][which] {
                    return None;
                }
                let entry = state.halves.entry(n).or_insert((total, [None, None]));
                if entry.0 != total {
                    return None;
                }
                entry.1[which] = Some(bytes.to_vec());
                if entry.1.iter().any(Option::is_none) {
                    return Some(());
                }
                entry.1.clone().into_iter().flatten().flatten().collect()
            }
        };
        state.halves.remove(&n);
        let segment = Segment {
            starts: kind >> 4 == 5,
            continues: kind & 2 != 0,
            data,
            delivered: false,
        };
        state.held.insert(n, segment);
        if channel == 4 {
            state.complete(n, channel, out);
        }
        // Whatever is in sequence now leaves the window. An ordered message is built here,
        // and so is one without order that was not complete before its turn.
        while let Some(segment) = state.held.remove(&state.wanted) {
            state.wanted += 1;
            // A start inside a message, or a continuation of nothing.
            if channel == 4 && segment.starts == state.open {
                return None;
            }
            state.open = segment.continues;
            if !segment.delivered {
                state.message.extend(segment.data);
                if !segment.continues {
                    out.push((channel, std::mem::take(&mut state.message)));
                }
            }
        }
        Some(())
    }
}

impl Reliable {
    /// Deliver the message around `n` if all of it is held, whatever is missing before.
    fn complete(&mut self, n: u64, channel: u8, out: &mut Vec<(u8, Bytes)>) {
        let mut first = n;
        while !self.held.get(&first).is_some_and(|s| s.starts) {
            if first == 0 || !self.held.contains_key(&(first - 1)) {
                return;
            }
            first -= 1;
        }
        let mut last = n;
        loop {
            let Some(segment) = self.held.get(&last) else {
                return;
            };
            if !segment.continues {
                break;
            }
            last += 1;
        }
        let mut message = vec![];
        for (_, segment) in self.held.range_mut(first..=last) {
            segment.delivered = true;
            message.extend_from_slice(&segment.data);
        }
        out.push((channel, message));
    }
}
