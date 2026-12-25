//! Turns down, bin by bin, what is noise or left over echo, and tells whether anyone talks.
use crate::{
    echo::{Cancelled, Path},
    fft::{BINS, BLOCK, Fft, SIZE},
};

/// The least gain for noise, -15 dB. Lower makes speech sound under water.
const NOISE_FLOOR: f32 = 0.18;
/// The least gain for left over echo, -34 dB.
const ECHO_FLOOR: f32 = 0.02;
/// Gain while the speakers play and the filter has not learned yet.
const UNLEARNED: f32 = 0.1;
/// The same while it is not known whether the microphone hears the speakers.
const UNSURE: f32 = 0.3;
/// The noise is the lowest smoothed power of the last 8 parts of 200 ms, times this, since
/// the lowest lies below the mean.
const BIAS: f32 = 1.7;
const PARTS: usize = 8;
const PART: u32 = 20;
/// Bins that carry speech: 100 Hz to 6 kHz.
const SPEECH: std::ops::Range<usize> = 2..121;
/// Quieter than this is nobody talking: -55 dB of full scale.
const WHISPER: f32 = 3e-6;
/// Speech that is left has to be this much of the noise and echo to count.
const SPEAKING: f32 = 0.7;

/// Follows the noise in every bin.
struct Noise {
    smooth: [f32; BINS],
    lowest: [[f32; BINS]; PARTS],
    part: usize,
    count: u32,
    started: bool,
}
impl Noise {
    fn new() -> Self {
        Self {
            smooth: [0.0; BINS],
            lowest: [[f32::MAX; BINS]; PARTS],
            part: 0,
            count: 0,
            started: false,
        }
    }
    fn follow(&mut self, power: &[f32; BINS]) -> [f32; BINS] {
        let keep = if self.started { 0.8 } else { 0.0 };
        self.started = true;
        for f in 0..BINS {
            self.smooth[f] = keep * self.smooth[f] + (1.0 - keep) * power[f];
            let low = &mut self.lowest[self.part][f];
            *low = low.min(self.smooth[f]);
        }
        self.count += 1;
        let out =
            std::array::from_fn(|f| BIAS * self.lowest.iter().fold(f32::MAX, |a, p| a.min(p[f])));
        if self.count == PART {
            self.count = 0;
            self.part = (self.part + 1) % PARTS;
            self.lowest[self.part] = [f32::MAX; BINS];
        }
        out
    }
}

pub struct Suppressor {
    window: [f32; SIZE],
    last_rest: [f32; BLOCK],
    last_echo: [f32; BLOCK],
    /// The half of the last block that the next one is added to.
    tail: [f32; BLOCK],
    noise: Noise,
    /// Power of the speech that was let through last.
    clean: [f32; BINS],
    /// Power of the echo left over, which dies away slowly.
    left: [f32; BINS],
    /// Echo left over per echo taken out.
    leak: f32,
    duck: f32,
}

impl Suppressor {
    pub fn new() -> Self {
        // Twice this window, on the way in and out, adds up to one.
        let window =
            std::array::from_fn(|i| (std::f32::consts::PI * (i as f32 + 0.5) / SIZE as f32).sin());
        Self {
            window,
            last_rest: [0.0; BLOCK],
            last_echo: [0.0; BLOCK],
            tail: [0.0; BLOCK],
            noise: Noise::new(),
            clean: [0.0; BINS],
            left: [0.0; BINS],
            leak: 0.3,
            duck: 1.0,
        }
    }

    fn windowed(&self, last: &[f32; BLOCK], new: &[f32; BLOCK]) -> [f32; SIZE] {
        std::array::from_fn(|i| {
            let s = if i < BLOCK { last[i] } else { new[i - BLOCK] };
            s * self.window[i]
        })
    }

    /// Learn how much echo the filter leaves, from the times when it is about all there is.
    fn measure_leak(&mut self, power: &[f32; BINS], noise: &[f32; BINS], echo: &[f32; BINS]) {
        let over: f32 = SPEECH.map(|f| (power[f] - noise[f]).max(0.0)).sum();
        let taken: f32 = SPEECH.map(|f| echo[f]).sum();
        if taken < 1e-3 {
            return;
        }
        let now = (over / taken).min(1.0);
        // Down fast and up slowly: somebody talking here must not count as echo.
        let rate = if now < self.leak { 0.1 } else { 0.01 };
        self.leak = (self.leak + rate * (now - self.leak)).max(0.003);
    }

    /// The next block of what to send, 10 ms behind, and whether it is speech.
    pub fn process(&mut self, fft: &Fft, from: &Cancelled) -> ([f32; BLOCK], bool) {
        let rest = fft.forward(&self.windowed(&self.last_rest, &from.rest));
        let echo = fft.forward(&self.windowed(&self.last_echo, &from.echo));
        (self.last_rest, self.last_echo) = (from.rest, from.echo);
        let power: [f32; BINS] = std::array::from_fn(|f| rest[f].power());
        let echo: [f32; BINS] = std::array::from_fn(|f| echo[f].power());
        let noise = self.noise.follow(&power);
        if from.far {
            self.measure_leak(&power, &noise, &echo);
        }

        let wanted = match (from.far, from.learned, from.path) {
            (true, false, Path::Echo) => UNLEARNED,
            (true, false, Path::Unknown) => UNSURE,
            _ => 1.0,
        };
        // Down at once, up over a few blocks.
        self.duck = wanted.min(self.duck + 0.2);

        let mut out = rest;
        let (mut speech, mut others) = (0.0, 0.0);
        for f in 0..BINS {
            self.left[f] = (2.0 * self.leak * echo[f]).max(0.6 * self.left[f]);
            let against = noise[f] + self.left[f] + 1e-9;
            let now = (power[f] / against - 1.0).max(0.0);
            let ratio = 0.95 * self.clean[f] / against + 0.05 * now;
            let floor = ((noise[f] * NOISE_FLOOR * NOISE_FLOOR
                + self.left[f] * ECHO_FLOOR * ECHO_FLOOR)
                / against)
                .sqrt();
            // Below 75 Hz there is only hum.
            let gain = match f {
                0 | 1 => 0.0,
                _ => (ratio / (1.0 + ratio)).max(floor) * self.duck,
            };
            out[f] = rest[f].scale(gain);
            self.clean[f] = gain * gain * power[f];
            if SPEECH.contains(&f) {
                speech += self.clean[f];
                others += noise[f] + self.left[f];
            }
        }
        let time = fft.inverse(&out);
        let block: [f32; BLOCK] = std::array::from_fn(|i| self.tail[i] + time[i] * self.window[i]);
        self.tail = std::array::from_fn(|i| time[BLOCK + i] * self.window[BLOCK + i]);
        // From the sum over bins to the mean square of the samples, halved by the window.
        let level = 4.0 * speech / (SIZE * SIZE) as f32;
        (block, level > WHISPER && speech > SPEAKING * others)
    }
}
