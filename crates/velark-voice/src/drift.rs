//! The speakers and the microphone may run on two clocks, which makes the echo creep, a few
//! samples a second. The filter cannot follow that well. It can tell by how much it was
//! moved, and from that the sound of the speakers is stretched to fit the microphone.
use crate::fft::{BINS, BLOCK, SILENT, Spectrum};
use std::collections::VecDeque;

/// The most that is assumed between two sound cards, parts per million times a million.
const MOST: f32 = 3e-4;
/// Blocks between two looks at the filter.
const EVERY: u32 = 50;
/// How much of what is seen is believed each time.
const TRUST: f32 = 0.3;
/// Samples that are kept back, since reading looks a little ahead.
const SPARE: usize = 8;

pub struct Drift {
    far: VecDeque<f32>,
    /// Between the first and the second sample of `far`.
    part: f32,
    /// How much faster the speakers' sound is read.
    rate: f32,
    blocks: u32,
    before: Vec<Spectrum>,
}

impl Drift {
    pub fn new(parts: usize) -> Self {
        let mut far = VecDeque::with_capacity(4 * BLOCK);
        far.resize(SPARE, 0.0);
        Self {
            far,
            part: 0.0,
            rate: 0.0,
            blocks: 0,
            before: vec![SILENT; parts],
        }
    }

    /// How many samples of what was played are needed for `samples` of the microphone.
    /// Taking just these keeps the queue before from growing or running dry.
    pub fn wanted(&self, samples: usize) -> usize {
        let read = (samples as f32 * (1.0 + self.rate) + self.part) as usize;
        (read + SPARE).saturating_sub(self.far.len())
    }

    /// What was played, as much as `wanted` says. More than fits is dropped.
    pub fn feed(&mut self, played: &[f32]) {
        self.far.extend(played);
        let over = self.far.len().saturating_sub(4 * BLOCK);
        self.far.drain(..over);
    }

    /// The next block of what was played, at the pace of the microphone.
    pub fn stretch(&mut self) -> [f32; BLOCK] {
        std::array::from_fn(|_| {
            // A curve through four samples.
            let s = |i: usize| self.far.get(i).copied().unwrap_or(0.0);
            let (a, b, c, d, t) = (s(0), s(1), s(2), s(3), self.part);
            let value = b + 0.5
                * t
                * (c - a + t * (2.0 * a - 5.0 * b + 4.0 * c - d + t * (3.0 * (b - c) + d - a)));
            self.part += 1.0 + self.rate;
            while self.part >= 1.0 {
                self.part -= 1.0;
                self.far.pop_front();
            }
            value
        })
    }

    /// Look at how the filter has moved. `steady` when it can be believed.
    pub fn watch(&mut self, filter: &[Spectrum], steady: bool) {
        self.blocks += 1;
        if self.blocks < EVERY {
            return;
        }
        self.blocks = 0;
        if steady {
            self.rate += TRUST * moved(&self.before, filter) / (EVERY as usize * BLOCK) as f32;
            self.rate = self.rate.clamp(-MOST, MOST);
        }
        self.before.copy_from_slice(filter);
    }
}

/// By how many samples `now` lies before `old`, from how the phase turns with the pitch.
fn moved(old: &[Spectrum], now: &[Spectrum]) -> f32 {
    let (mut up, mut down) = (0.0, 0.0);
    let (mut same, mut size_old, mut size_now) = (0.0, 0.0, 0.0);
    for f in 4..BINS / 2 {
        let (mut re, mut im) = (0.0, 0.0);
        for (old, now) in old.iter().zip(now) {
            let both = now[f] * old[f].conj();
            (re, im) = (re + both.re, im + both.im);
            size_old += old[f].power();
            size_now += now[f].power();
        }
        let size = f32::hypot(re, im);
        let turn = std::f32::consts::TAU * f as f32 / (2 * BLOCK) as f32;
        same += size;
        up += size * turn * im.atan2(re);
        down += size * turn * turn;
    }
    // Two filters that have little to do with each other say nothing.
    if same < 0.8 * (size_old * size_now).sqrt() || down <= 0.0 {
        return 0.0;
    }
    (up / down).clamp(-1.5, 1.5)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fft::C;

    #[test]
    fn a_shifted_filter_tells_by_how_much() {
        let old: Spectrum = std::array::from_fn(|f| C {
            re: 1.0 + (f % 3) as f32,
            im: 0.5,
        });
        for shift in [-0.8, 0.3, 1.0] {
            let now: Spectrum = std::array::from_fn(|f| {
                let angle = std::f32::consts::TAU * f as f32 / (2 * BLOCK) as f32 * shift;
                old[f]
                    * C {
                        re: angle.cos(),
                        im: angle.sin(),
                    }
            });
            let found = moved(&[old], &[now]);
            assert!((found - shift).abs() < 0.01, "{found} for {shift}");
        }
    }
}
