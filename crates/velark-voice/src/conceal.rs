//! Covers gaps in one voice. It goes on at the pitch of what was last heard, fades out, and
//! blends back when real sound returns. The same blending starts a voice without a click.
//!
//! It runs inside the audio callback: no allocation, and the one search for the pitch at the
//! start of a gap is about 40,000 multiplications.

/// Samples that are remembered, 40 ms.
const HISTORY: usize = 960;
/// The shortest and longest pitch period that is looked for: 400 to 62 Hz.
const SHORT: usize = 60;
const LONG: usize = 384;
/// What is repeated is at least this long, so several short periods. One alone turns hiss
/// into a buzz.
const CYCLE: usize = 200;
/// Samples that are compared to find the period.
const WINDOW: usize = 480;
/// A gap is filled in full for 10 ms, then fades out until 60 ms.
const HELD: usize = 240;
const SILENT_AT: usize = 1440;
/// Samples over which real sound takes over again, 1 ms. Longer mixes two sounds that are
/// out of step, and measured worse.
const BLEND: usize = 24;

struct Gap {
    period: usize,
    /// Samples made up so far.
    made: usize,
    /// Real samples blended in so far.
    back: usize,
    /// How far off the first made up sample would be.
    step: f32,
}

pub struct Conceal {
    /// What was given out, the oldest at `next`.
    past: [f32; HISTORY],
    next: usize,
    /// Whole periods, to be repeated.
    cycle: [f32; 2 * CYCLE],
    gap: Option<Gap>,
}
impl Default for Conceal {
    fn default() -> Self {
        // Silence before the first sample, so that it fades in.
        Self {
            past: [0.0; HISTORY],
            next: 0,
            cycle: [0.0; 2 * CYCLE],
            gap: Some(Gap {
                period: CYCLE,
                made: SILENT_AT,
                back: 0,
                step: 0.0,
            }),
        }
    }
}
impl Conceal {
    /// The sample to give out for a real one.
    pub fn real(&mut self, sample: f32) -> f32 {
        let out = match &mut self.gap {
            None => sample,
            Some(gap) => {
                let made = gap.sample(&self.cycle);
                gap.back += 1;
                let part = gap.back as f32 / (BLEND + 1) as f32;
                let out = made + part * (sample - made);
                if gap.back == BLEND {
                    self.gap = None;
                }
                out
            }
        };
        self.remember(out)
    }

    /// The sample to give out when there is none. Exact silence after 60 ms.
    pub fn fake(&mut self) -> f32 {
        if self.gap.as_ref().is_none_or(|g| g.back > 0) {
            self.cut();
        }
        let out = self.gap.as_mut().map_or(0.0, |g| g.sample(&self.cycle));
        self.remember(out)
    }

    /// Call when samples are left out, so that what follows is blended in.
    pub fn cut(&mut self) {
        let mut past = [0.0; HISTORY];
        past[..HISTORY - self.next].copy_from_slice(&self.past[self.next..]);
        past[HISTORY - self.next..].copy_from_slice(&self.past[..self.next]);
        let one = period(&past);
        let period = one * CYCLE.div_ceil(one);
        let (last, before) = (&past[HISTORY - period..], &past[HISTORY - 2 * period..]);
        // The end of the cycle leads into its start, as the sound before it did.
        let overlap = period / 4;
        for i in 0..period {
            let part = (i + 1).saturating_sub(period - overlap) as f32 / (overlap + 1) as f32;
            self.cycle[i] = last[i] + part * (before[i] - last[i]);
        }
        self.gap = Some(Gap {
            period,
            made: 0,
            back: 0,
            step: past[HISTORY - 1] - past[HISTORY - period - 1],
        });
    }

    fn remember(&mut self, sample: f32) -> f32 {
        self.past[self.next] = sample;
        self.next = (self.next + 1) % HISTORY;
        sample
    }
}
impl Gap {
    fn sample(&mut self, cycle: &[f32; 2 * CYCLE]) -> f32 {
        let at = self.made;
        self.made = (at + 1).min(SILENT_AT);
        if at >= SILENT_AT {
            return 0.0;
        }
        let smooth = (self.period / 4).min(48);
        let off = self.step * smooth.saturating_sub(at) as f32 / smooth as f32;
        let volume = (SILENT_AT - at).min(SILENT_AT - HELD) as f32 / (SILENT_AT - HELD) as f32;
        (cycle[at % self.period] + off) * volume
    }
}

/// After how many samples the end of `past` looks most like itself.
fn period(past: &[f32; HISTORY]) -> usize {
    let likeness = |lag: usize, every: usize| {
        let (mut both, mut other) = (0.0, 1e-9);
        let mut i = HISTORY - WINDOW;
        while i < HISTORY {
            both += past[i] * past[i - lag];
            other += past[i - lag] * past[i - lag];
            i += every;
        }
        both / f32::sqrt(other)
    };
    let best = |lags: &mut dyn Iterator<Item = usize>, every| {
        lags.map(|lag| (likeness(lag, every), lag))
            .max_by(|a, b| a.0.total_cmp(&b.0))
            .map_or(SHORT, |found| found.1)
    };
    // Roughly first, then to the sample.
    let near = best(&mut (SHORT..=LONG).step_by(2), 2);
    best(
        &mut (near.saturating_sub(1).max(SHORT)..=(near + 1).min(LONG)),
        1,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wave(i: usize) -> f32 {
        // 150 Hz and two overtones.
        let t = std::f32::consts::TAU * i as f32 / 160.0;
        0.3 * t.sin() + 0.2 * (2.0 * t + 1.0).sin() + 0.1 * (5.0 * t).sin()
    }

    fn after(samples: usize) -> Conceal {
        let mut conceal = Conceal::default();
        for i in 0..samples {
            conceal.real(wave(i));
        }
        conceal
    }

    #[test]
    fn a_steady_voice_goes_on_at_its_pitch_and_dies_away() {
        let mut conceal = after(2000);
        for i in 2000..2000 + HELD {
            let made = conceal.fake();
            assert!((made - wave(i)).abs() < 0.02, "{i}: {made} {}", wave(i));
        }
        let rest: Vec<f32> = (0..2 * SILENT_AT).map(|_| conceal.fake()).collect();
        assert!(rest[SILENT_AT - HELD..].iter().all(|s| *s == 0.0));
    }

    #[test]
    fn nothing_jumps_at_either_end_of_a_gap() {
        let mut conceal = after(2000);
        let mut out = vec![conceal.real(wave(2000))];
        out.extend((0..960).map(|_| conceal.fake()));
        // Real sound comes back out of step.
        out.extend((0..960).map(|i| conceal.real(wave(i + 37))));
        // The wave itself moves by up to 0.04 a sample.
        let jump = out.windows(2).map(|w| (w[1] - w[0]).abs());
        assert!(jump.fold(0.0, f32::max) < 0.05);
        assert_eq!(out[out.len() - 1], wave(959 + 37));
    }

    #[test]
    fn a_voice_fades_in() {
        let mut conceal = Conceal::default();
        let out: Vec<f32> = (0..BLEND + 2).map(|_| conceal.real(0.5)).collect();
        assert!(out[0] < 0.03 && out[BLEND / 2] < 0.3);
        assert_eq!(out[BLEND + 1], 0.5);
    }
}
