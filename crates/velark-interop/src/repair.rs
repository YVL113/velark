//! GF(2^8) arithmetic, parity over fragments and sums over packets.
use std::collections::BTreeMap;

use super::client::{Bytes, take};
use super::message::FRAGMENT;

/// Small frames of one packet that sums cover.
pub(super) const SYMBOL: usize = 640;
/// Largest payload of a small frame.
pub(super) const SMALL: usize = 300;

fn mul(mut a: u8, mut b: u8) -> u8 {
    let mut product = 0;
    while b != 0 {
        if b & 1 != 0 {
            product ^= a;
        }
        a = (a << 1) ^ if a & 0x80 != 0 { 0x1d } else { 0 };
        b >>= 1;
    }
    product
}

fn inverse(a: u8) -> u8 {
    assert_ne!(a, 0);
    // a^254, since a^255 = 1.
    (0..253).fold(a, |power, _| mul(power, a))
}

fn add_scaled(into: &mut Bytes, from: &[u8], factor: u8) {
    if into.len() < from.len() {
        into.resize(from.len(), 0);
    }
    for (a, &b) in into.iter_mut().zip(from) {
        *a ^= mul(b, factor);
    }
}

fn parity_factor(row: u8, fragment: usize) -> u8 {
    let i = fragment as u8;
    mul(255 ^ i, inverse((255 - row) ^ i))
}

/// Parity row over all fragments of a message, the last one padded with zeros.
pub(super) fn parity(message: &[u8], row: u8) -> Bytes {
    let mut sum = vec![0; FRAGMENT];
    for (i, fragment) in message.chunks(FRAGMENT).enumerate() {
        add_scaled(&mut sum, fragment, parity_factor(row, i));
    }
    sum
}

/// A linear equation: unknown -> factor, and the value of the combination.
#[derive(Clone)]
struct Equation {
    unknown: BTreeMap<u64, u8>,
    value: Bytes,
}

/// Gauss-Jordan elimination. Returns the unknowns the equations determine.
fn solve(mut equations: Vec<Equation>) -> Vec<(u64, Bytes)> {
    for row in 0..equations.len() {
        let Some((&pivot, &factor)) = equations[row].unknown.first_key_value() else {
            continue;
        };
        let scale = inverse(factor);
        let mut lead = equations[row].clone();
        lead.unknown.values_mut().for_each(|f| *f = mul(*f, scale));
        lead.value.iter_mut().for_each(|b| *b = mul(*b, scale));
        for (i, other) in equations.iter_mut().enumerate() {
            let Some(&factor) = other.unknown.get(&pivot) else {
                continue;
            };
            if i == row {
                continue;
            }
            for (&unknown, &f) in &lead.unknown {
                let entry = other.unknown.entry(unknown).or_default();
                *entry ^= mul(f, factor);
                if *entry == 0 {
                    other.unknown.remove(&unknown);
                }
            }
            add_scaled(&mut other.value, &lead.value, factor);
        }
        equations[row] = lead;
    }
    equations
        .into_iter()
        .filter(|e| e.unknown.len() == 1)
        .map(|e| (*e.unknown.first_key_value().unwrap().0, e.value))
        .collect()
}

/// Fill the gaps in `parts` from parity rows, if there are enough of them.
pub(super) fn rebuild(
    parts: &mut [Option<Bytes>],
    rows: &BTreeMap<u8, Bytes>,
    last: usize,
) -> bool {
    let missing: Vec<_> = (0..parts.len()).filter(|&i| parts[i].is_none()).collect();
    if missing.len() > rows.len() {
        return false;
    }
    let equations = rows.iter().take(missing.len()).map(|(&row, data)| {
        let mut value = data.clone();
        for (i, part) in parts.iter().enumerate() {
            if let Some(part) = part {
                add_scaled(&mut value, part, parity_factor(row, i));
            }
        }
        let unknown = missing
            .iter()
            .map(|&i| (i as u64, parity_factor(row, i)))
            .collect();
        Equation { unknown, value }
    });
    let count = parts.len();
    // Any `count` frames rebuild the message, so every gap is solved.
    for (i, mut value) in solve(equations.collect()) {
        if i as usize + 1 == count {
            value.truncate(last);
        }
        parts[i as usize] = Some(value);
    }
    parts.iter().all(Option::is_some)
}

fn sum_factor(row: u8, packet: u64) -> u8 {
    inverse((128 + (row & 127)) ^ (packet % 128) as u8)
}

/// The source symbol of a packet: the length of its small frames, then the frames.
fn symbol(frames: &[u8]) -> Bytes {
    assert!(frames.len() <= SYMBOL);
    [&(frames.len() as u16).to_be_bytes()[..], frames].concat()
}

/// A SUM frame carried by packet `carrier` over the small frames of `packets`.
pub(super) fn sum(row: u8, carrier: u64, packets: &[(u64, &[u8])]) -> Bytes {
    let newest = packets.iter().map(|p| p.0).max().unwrap();
    let mut mask = 0u64;
    let mut value = vec![];
    for &(pn, frames) in packets {
        mask |= 1 << (newest - pn);
        add_scaled(&mut value, &symbol(frames), sum_factor(row, pn));
    }
    let mut frame = vec![7, row, u8::try_from(carrier - newest).unwrap()];
    if row & 128 == 0 {
        frame.extend(u16::try_from(mask).unwrap().to_be_bytes());
    } else {
        frame.extend(mask.to_be_bytes());
    }
    if value.len() < 128 {
        frame.push(value.len() as u8);
    } else {
        frame.extend((value.len() as u16 | 0x8000).to_be_bytes());
    }
    frame.extend(value);
    frame
}

/// Receiver state for sums.
#[derive(Default)]
pub(super) struct Sums {
    /// Set by the first sum. Nothing is kept before that.
    keeping: bool,
    symbols: BTreeMap<u64, Bytes>,
    unsolved: Vec<Equation>,
}

impl Sums {
    /// Note the small frames of a packet that arrived or was rebuilt.
    pub fn keep(&mut self, pn: u64, frames: &[u8]) {
        if !self.keeping {
            return;
        }
        let known = symbol(frames);
        for equation in &mut self.unsolved {
            if let Some(factor) = equation.unknown.remove(&pn) {
                add_scaled(&mut equation.value, &known, factor);
            }
        }
        self.unsolved.retain(|e| !e.unknown.is_empty());
        self.symbols.insert(pn, known);
        while self.symbols.len() > 64 {
            self.symbols.pop_first();
        }
    }

    /// Read a SUM frame that arrived in packet `carrier`.
    pub fn read(&mut self, carrier: u64, input: &mut &[u8]) -> Option<()> {
        let [row, distance] = take(input)?;
        let mask = if row & 128 == 0 {
            u64::from(u16::from_be_bytes(take(input)?))
        } else {
            u64::from_be_bytes(take(input)?)
        };
        let [first] = take(input)?;
        let len = if first < 128 {
            usize::from(first)
        } else {
            usize::from(u16::from_be_bytes([first & 127, take::<1>(input)?[0]]))
        };
        if !(2..=SYMBOL + 2).contains(&len) || mask == 0 {
            return None;
        }
        let (data, rest) = input.split_at_checked(len)?;
        *input = rest;
        self.keeping = true;
        let newest = carrier.checked_sub(distance.into())?;
        let mut equation = Equation {
            unknown: BTreeMap::new(),
            value: data.to_vec(),
        };
        for bit in (0..64).filter(|bit| mask & (1 << bit) != 0) {
            let pn = newest.checked_sub(bit)?;
            let factor = sum_factor(row, pn);
            match self.symbols.get(&pn) {
                Some(known) => add_scaled(&mut equation.value, known, factor),
                None => {
                    equation.unknown.insert(pn, factor);
                }
            }
        }
        if !equation.unknown.is_empty() && equation.unknown.len() <= 32 {
            if self.unsolved.len() == 16 {
                self.unsolved.remove(0);
            }
            self.unsolved.push(equation);
        }
        Some(())
    }

    /// Small frames of the packets that can be rebuilt now. `None` is malformed.
    pub fn solve(&mut self) -> Option<Vec<(u64, Bytes)>> {
        let mut rebuilt = vec![];
        for (pn, value) in solve(self.unsolved.clone()) {
            let mut input = &value[..];
            let len = usize::from(u16::from_be_bytes(take(&mut input)?));
            let frames = input.get(..len)?.to_vec();
            self.keep(pn, &frames);
            rebuilt.push((pn, frames));
        }
        Some(rebuilt)
    }
}

#[test]
fn field() {
    for a in 1..=255 {
        assert_eq!(mul(a, inverse(a)), 1);
    }
    // x^8 = x^4 + x^3 + x^2 + 1.
    assert_eq!(mul(0x80, 2), 0x1d);
    assert!((0..128).all(|i| parity_factor(0, i) == 1));
}
