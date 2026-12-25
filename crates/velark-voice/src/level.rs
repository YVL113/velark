//! Brings every speaker to about the same loudness, since microphones differ by 30 dB, and
//! keeps peaks from clipping.
//!
//! It runs on the sender, at the end of the cleaning: only there is it known what is speech
//! and what is noise or echo, and the echo canceller has done its work before. The gain only
//! moves while somebody talks, so pauses do not pump.
use crate::fft::BLOCK;

/// The mean loudness of speech to aim for, -20 dB of full scale.
const TARGET: f32 = -20.0;
/// The most it turns up and down, dB.
const UP: f32 = 24.0;
const DOWN: f32 = -18.0;
/// Turning up never brings the noise above this, dB of full scale.
const NOISE_CEILING: f32 = -50.0;
/// Blocks of 10 ms with speech before it moves at all.
const HEARD: u32 = 20;
/// Blocks over which the loudness is averaged, 3 s of speech.
const MEMORY: u32 = 300;
/// Blocks of speech during which it moves faster, to find a new microphone soon.
const SETTLING: u32 = 200;
/// dB a block: 6 dB a second up, 20 down, and three times that at first.
const RISE: f32 = 0.06;
const FALL: f32 = 0.2;
/// Peaks are held below this.
const CEILING: f32 = 0.9;
/// The limiter lets go in about 100 ms.
const RELEASE: f32 = 1.0 / 2400.0;

/// Turns down at once what would be louder than the ceiling, and lets go slowly. It adds no
/// delay, and below the ceiling it changes nothing.
pub struct Limiter(f32);
impl Default for Limiter {
    fn default() -> Self {
        Self(1.0)
    }
}
impl Limiter {
    pub fn apply(&mut self, sample: f32) -> f32 {
        self.0 += (1.0 - self.0) * RELEASE;
        if sample.abs() * self.0 > CEILING {
            self.0 = CEILING / sample.abs();
        }
        sample * self.0
    }
}

fn db(power: f32) -> f32 {
    10.0 * (power + 1e-12).log10()
}

pub struct Leveller {
    /// Mean square of the speech.
    loudness: f32,
    /// Blocks of speech so far.
    heard: u32,
    /// Mean square of what is heard between words.
    noise: f32,
    gain: f32,
    /// The factor at the end of the last block.
    applied: f32,
    limiter: Limiter,
}
impl Default for Leveller {
    fn default() -> Self {
        Self {
            loudness: 0.0,
            heard: 0,
            noise: 0.0,
            gain: 0.0,
            applied: 1.0,
            limiter: Limiter::default(),
        }
    }
}
impl Leveller {
    /// How much it turns up, in dB.
    #[cfg(test)]
    pub fn gain(&self) -> f32 {
        self.gain
    }

    /// Level one block. `speech` says that somebody talks in it, `ours` that it cannot be
    /// an echo, so that its loudness says something about this microphone.
    pub fn process(&mut self, block: &mut [f32; BLOCK], speech: bool, ours: bool) {
        let power = block.iter().map(|s| s * s).sum::<f32>() / BLOCK as f32;
        if !speech {
            // Down at once and up by 1 dB a second, so that it finds the quiet between.
            let risen = (self.noise * 1.0023).max(1e-10);
            self.noise = if self.noise == 0.0 {
                power
            } else {
                power.min(risen)
            };
        } else if ours {
            self.judge(power);
        }
        let to = 10f32.powf(self.gain / 20.0);
        let step = (to - self.applied) / BLOCK as f32;
        for (i, s) in block.iter_mut().enumerate() {
            *s = self
                .limiter
                .apply(*s * (self.applied + step * (i + 1) as f32));
        }
        self.applied = to;
    }

    fn judge(&mut self, power: f32) {
        // The soft ends of syllables say little about how loud somebody talks.
        if self.heard >= HEARD && power < self.loudness / 100.0 {
            return;
        }
        self.heard = self.heard.saturating_add(1);
        self.loudness += (power - self.loudness) / self.heard.min(MEMORY) as f32;
        if self.heard < HEARD {
            return;
        }
        let quiet_enough = (NOISE_CEILING - db(self.noise)).max(0.0);
        let wanted = (TARGET - db(self.loudness))
            .clamp(DOWN, UP)
            .min(quiet_enough);
        let fast = if self.heard < SETTLING { 3.0 } else { 1.0 };
        self.gain += (wanted - self.gain).clamp(-FALL * fast, RISE * fast);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(leveller: &mut Leveller, level: f32, speech: bool, ours: bool, blocks: usize) -> f32 {
        let mut last = [0.0; BLOCK];
        for _ in 0..blocks {
            last = std::array::from_fn(|i| if i % 2 == 0 { level } else { -level });
            leveller.process(&mut last, speech, ours);
        }
        last[BLOCK - 2].abs()
    }

    #[test]
    fn quiet_and_loud_speakers_come_out_alike() {
        for level in [0.01, 0.03, 0.1, 0.3, 0.6] {
            let out = feed(&mut Leveller::default(), level, true, true, 1000);
            assert!((0.09..0.11).contains(&out), "{level}: {out}");
        }
    }

    #[test]
    fn pauses_and_echo_do_not_move_it() {
        let mut leveller = Leveller::default();
        feed(&mut leveller, 0.03, true, true, 1000);
        let gain = leveller.gain();
        feed(&mut leveller, 0.0005, false, true, 500);
        feed(&mut leveller, 0.003, true, false, 500);
        assert_eq!(leveller.gain(), gain);
    }

    #[test]
    fn loud_noise_keeps_it_from_turning_up() {
        let mut leveller = Leveller::default();
        feed(&mut leveller, 0.002, false, true, 100);
        feed(&mut leveller, 0.01, true, true, 1000);
        // The noise is at -54 dB, so there are 4 dB left.
        assert!((leveller.gain() - 4.0).abs() < 0.5, "{}", leveller.gain());
    }

    #[test]
    fn nothing_gets_past_the_ceiling() {
        let mut limiter = Limiter::default();
        assert_eq!(limiter.apply(0.5), 0.5);
        for i in 0..10_000 {
            let s = limiter.apply((i as f32 * 0.1).sin() * 3.0);
            assert!(s.abs() <= CEILING + 1e-6, "{s}");
        }
        for _ in 0..24_000 {
            limiter.apply(0.1);
        }
        assert!((limiter.apply(0.5) - 0.5).abs() < 1e-3, "it lets go");
    }
}
