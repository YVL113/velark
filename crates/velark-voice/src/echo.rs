//! Takes out of the microphone what the speakers play.
//!
//! An adaptive filter learns the way from the speakers to the microphone, one block of 10 ms
//! at a time, in the frequency domain. Sound cards add an unknown delay, so that is found
//! first and the filter placed behind it. Two filters run: one learns all the time, the other
//! is used for the output and only takes over what has proved better. So when both people
//! talk and the learning one goes astray, the output does not.
use crate::{
    drift::Drift,
    fft::{BINS, BLOCK, Fft, SILENT, SIZE, Spectrum},
};

/// Blocks of delay that are searched: up to 300 ms.
const LAGS: usize = 31;
/// Blocks of echo that the filter covers: 200 ms.
const PARTS: usize = 20;
/// The filter starts this many blocks before the delay found, in case that is a little late.
const BEFORE: usize = 2;
/// Blocks of the speakers that are remembered.
const KEPT: usize = LAGS + PARTS;
/// Step of the learning filter.
const STEP: f32 = 1.0;
/// How much the error slows the learning, which protects it while both talk.
const CAUTION: f32 = 1.0;
/// Part of the step that goes to the partitions by their size. Most of an echo comes early,
/// and this learns it in half the time.
const PROPORTION: f32 = 0.7;
/// Partitions whose tail is cut off each block, in turns. All of them would cost more and
/// gain little.
const TIDIED: usize = 4;
/// A block of the speakers is loud enough to make an echo.
const AUDIBLE: f32 = BLOCK as f32 * 1e-6;
/// Bins that tell the delay: 200 Hz to 5 kHz.
const HEARD: std::ops::Range<usize> = 4..101;
/// Coherence that shows that the microphone hears the speakers. Unrelated speech stays below.
const COHERENT: f32 = 0.18;

/// Whether the microphone hears the speakers at all.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Path {
    Unknown,
    Echo,
    /// Headphones, or nothing to hear.
    NoEcho,
}

/// What one block of the microphone became.
pub struct Cancelled {
    /// The microphone without the echo that the filter knows.
    pub rest: [f32; BLOCK],
    /// The echo that was taken out.
    pub echo: [f32; BLOCK],
    /// The speakers have played something that can be heard now.
    pub far: bool,
    /// The filter has taken out most of an echo before, so little needs to be done after it.
    pub learned: bool,
    pub path: Path,
}

type Filter = Vec<Spectrum>;

/// Which of the past blocks of the speakers the microphone resembles.
struct Delay {
    cross: Vec<Spectrum>,
    far: Vec<[f32; BINS]>,
    near: [f32; BINS],
    /// Audible blocks so far.
    seen: u32,
    /// Blocks in a row with a clear likeness.
    clear: u32,
    path: Path,
}
impl Delay {
    fn new() -> Self {
        Self {
            cross: vec![SILENT; LAGS],
            far: vec![[0.0; BINS]; LAGS],
            near: [0.0; BINS],
            seen: 0,
            clear: 0,
            path: Path::Unknown,
        }
    }

    /// The block of the speakers, counted back, that is heard now, once that is clear.
    fn find(&mut self, mic: &Spectrum, past: impl Fn(usize) -> Spectrum) -> Option<usize> {
        const KEEP: f32 = 0.95;
        for f in HEARD {
            self.near[f] = KEEP * self.near[f] + (1.0 - KEEP) * mic[f].power();
        }
        let mut score = [0.0; LAGS];
        for (lag, score) in score.iter_mut().enumerate() {
            let x = past(lag);
            let (cross, far) = (&mut self.cross[lag], &mut self.far[lag]);
            for f in HEARD {
                cross[f] = cross[f].scale(KEEP) + (mic[f] * x[f].conj()).scale(1.0 - KEEP);
                far[f] = KEEP * far[f] + (1.0 - KEEP) * x[f].power();
                *score += cross[f].power() / (far[f] * self.near[f] + 1e-9);
            }
            *score /= HEARD.len() as f32;
        }
        self.seen += 1;
        // Coherence of a short history is high by chance.
        if self.seen < 40 {
            return None;
        }
        let best = (0..LAGS).max_by(|a, b| score[*a].total_cmp(&score[*b]))?;
        if score[best] > COHERENT {
            self.clear += 1;
            // Ten in a row, so that two people who by chance sound alike do not count.
            if self.clear >= 10 {
                self.path = Path::Echo;
                return Some(best);
            }
            return None;
        }
        self.clear = 0;
        if self.seen > 300 && self.path == Path::Unknown {
            self.path = Path::NoEcho;
        }
        None
    }
}

pub struct Canceller {
    /// Spectra of the last two blocks of the speakers, the newest at `now`.
    far: Vec<Spectrum>,
    energy: [f32; KEPT],
    now: usize,
    last_far: [f32; BLOCK],
    last_mic: [f32; BLOCK],
    delay: Delay,
    drift: Drift,
    /// Blocks between the speakers and the first partition of the filter.
    offset: usize,
    moving: (usize, u32),
    learning: Filter,
    used: Filter,
    /// Smoothed loudness of the speakers in the reach of the filter.
    reach: [f32; BINS],
    tidy: usize,
    /// Smoothed energy of the microphone, and of the rest of each filter.
    heard: f32,
    rest_learning: f32,
    rest_used: f32,
    better: u32,
    harmful: u32,
    /// The same over longer, to judge how much is taken out.
    long: (f32, f32),
    learned: bool,
    /// How often it had to start over.
    pub resets: u32,
}

impl Canceller {
    pub fn new() -> Self {
        Self {
            far: vec![SILENT; KEPT],
            energy: [0.0; KEPT],
            now: 0,
            last_far: [0.0; BLOCK],
            last_mic: [0.0; BLOCK],
            delay: Delay::new(),
            drift: Drift::new(PARTS),
            offset: 0,
            moving: (0, 0),
            learning: vec![SILENT; PARTS],
            used: vec![SILENT; PARTS],
            reach: [0.0; BINS],
            tidy: 0,
            heard: 0.0,
            rest_learning: 0.0,
            rest_used: 0.0,
            better: 0,
            harmful: 0,
            long: (0.0, 0.0),
            learned: false,
            resets: 0,
        }
    }

    /// Where the block that was played `ago` blocks ago is kept.
    fn at(&self, ago: usize) -> usize {
        (self.now + KEPT - ago) % KEPT
    }

    fn keep(&mut self, fft: &Fft, far: &[f32; BLOCK]) {
        let mut two = [0.0; SIZE];
        two[..BLOCK].copy_from_slice(&self.last_far);
        two[BLOCK..].copy_from_slice(far);
        self.last_far = *far;
        self.now = (self.now + 1) % KEPT;
        self.far[self.now] = fft.forward(&two);
        self.energy[self.now] = far.iter().map(|s| s * s).sum();
    }

    /// Move the filter so that it starts before the delay, and keep what it has learned.
    fn follow(&mut self, lag: usize) {
        let wanted = lag.saturating_sub(BEFORE);
        // Small steps are within the reach of the filter, which follows them by itself.
        if wanted + 1 >= self.offset && wanted <= self.offset + 2 {
            self.moving = (0, 0);
            return;
        }
        self.moving = match self.moving {
            (to, count) if to.abs_diff(wanted) <= 1 => (wanted, count + 1),
            _ => (wanted, 1),
        };
        // Once or twice could be chance. This is 50 ms.
        if self.moving.1 < 5 {
            return;
        }
        for filter in [&mut self.learning, &mut self.used] {
            let old = filter.clone();
            for (part, new) in filter.iter_mut().enumerate() {
                let from = (part + wanted).checked_sub(self.offset);
                *new = from.and_then(|i| old.get(i)).copied().unwrap_or(SILENT);
            }
        }
        self.offset = wanted;
        self.moving = (0, 0);
    }

    /// The echo that `filter` expects in this block.
    fn expect(&self, fft: &Fft, filter: &Filter) -> [f32; BLOCK] {
        let mut sum = SILENT;
        for (part, weights) in filter.iter().enumerate() {
            let x = &self.far[self.at(self.offset + part)];
            for f in 0..BINS {
                sum[f] += weights[f] * x[f];
            }
        }
        // The first half wraps around and is not the echo.
        let out = fft.inverse(&sum);
        std::array::from_fn(|i| out[BLOCK + i])
    }

    fn learn(&mut self, fft: &Fft, rest: &[f32; BLOCK]) {
        let mut two = [0.0; SIZE];
        two[BLOCK..].copy_from_slice(rest);
        let error = fft.forward(&two);
        let mut power = [0.0; BINS];
        for part in 0..PARTS {
            let x = &self.far[self.at(self.offset + part)];
            for f in 0..BINS {
                power[f] += x[f].power();
            }
        }
        let mut step = SILENT;
        for f in 0..BINS {
            self.reach[f] = (0.9 * self.reach[f] + 0.1 * power[f]).max(power[f]);
            let against = self.reach[f] + CAUTION * PARTS as f32 * error[f].power() + 1e-3;
            step[f] = error[f].scale(STEP / against);
        }
        let size: [f32; PARTS] = std::array::from_fn(|p| {
            self.learning[p]
                .iter()
                .map(|w| w.power())
                .sum::<f32>()
                .sqrt()
        });
        let total: f32 = size.iter().sum::<f32>() + 1e-9;
        for part in 0..PARTS {
            let x = self.far[self.at(self.offset + part)];
            let share = 1.0 - PROPORTION + PROPORTION * PARTS as f32 * size[part] / total;
            let weights = &mut self.learning[part];
            for f in 0..BINS {
                weights[f] += step[f].scale(share) * x[f].conj();
            }
        }
        for _ in 0..TIDIED {
            let weights = &mut self.learning[self.tidy];
            let mut time = fft.inverse(weights);
            time[BLOCK..].fill(0.0);
            *weights = fft.forward(&time);
            self.tidy = (self.tidy + 1) % PARTS;
        }
    }

    fn start_over(&mut self) {
        self.learning.fill(SILENT);
        self.used.fill(SILENT);
        self.rest_learning = self.heard;
        self.rest_used = self.heard;
        (self.better, self.harmful) = (0, 0);
        self.long = (0.0, 0.0);
        self.learned = false;
        self.resets += 1;
    }

    /// How many samples of what was played the next `samples` of the microphone need.
    pub fn wanted(&self, samples: usize) -> usize {
        self.drift.wanted(samples)
    }
    pub fn feed(&mut self, played: &[f32]) {
        self.drift.feed(played);
    }

    pub fn process(&mut self, fft: &Fft, mic: &[f32; BLOCK]) -> Cancelled {
        let far = self.drift.stretch();
        self.keep(fft, &far);
        let reach = (0..self.offset + PARTS / 2).map(|ago| self.energy[self.at(ago)]);
        let audible = reach.fold(0.0, f32::max) > AUDIBLE;

        let mut two = [0.0; SIZE];
        two[..BLOCK].copy_from_slice(&self.last_mic);
        two[BLOCK..].copy_from_slice(mic);
        self.last_mic = *mic;
        // Silence of the speakers tells nothing about the delay.
        if (0..LAGS).any(|lag| self.energy[self.at(lag)] > AUDIBLE) {
            let spectrum = fft.forward(&two);
            let (ring, now) = (&self.far, self.now);
            let past = |lag| ring[(now + KEPT - lag) % KEPT];
            if let Some(lag) = self.delay.find(&spectrum, past) {
                self.follow(lag);
            }
        }

        let energy = |s: &[f32; BLOCK]| s.iter().map(|s| s * s).sum::<f32>();
        let minus = |echo: &[f32; BLOCK]| std::array::from_fn(|i| mic[i] - echo[i]);
        let learned_echo = self.expect(fft, &self.learning);
        let learning_rest: [f32; BLOCK] = minus(&learned_echo);
        let mut echo = self.expect(fft, &self.used);
        let mut rest: [f32; BLOCK] = minus(&echo);
        if audible {
            self.learn(fft, &learning_rest);
        }
        self.drift.watch(&self.learning, audible && self.learned);
        self.judge(energy(mic), energy(&learning_rest), energy(&rest), audible);

        // Whatever happens to the filter, it never makes the microphone much louder.
        let (after, before) = (energy(&rest), energy(mic));
        if !after.is_finite() || after > 1.5 * before + 1e-6 {
            (rest, echo) = (*mic, [0.0; BLOCK]);
        }
        Cancelled {
            rest,
            echo,
            far: audible,
            learned: self.learned,
            path: self.delay.path,
        }
    }

    /// Decide which filter is worth keeping.
    fn judge(&mut self, mic: f32, learning: f32, used: f32, audible: bool) {
        if !(learning.is_finite() && used.is_finite()) {
            self.start_over();
            return;
        }
        let smooth = |old: &mut f32, new: f32| *old = 0.8 * *old + 0.2 * new;
        smooth(&mut self.heard, mic);
        smooth(&mut self.rest_learning, learning);
        smooth(&mut self.rest_used, used);
        if !audible {
            return;
        }
        let wins = self.rest_learning < 0.8 * self.rest_used && self.rest_learning < self.heard;
        self.better = if wins { self.better + 1 } else { 0 };
        if self.better >= 3 {
            self.used.clone_from(&self.learning);
            self.rest_used = self.rest_learning;
        } else if self.rest_learning > 4.0 * self.rest_used + AUDIBLE {
            // The learning one went astray, for instance because both talk.
            self.learning.clone_from(&self.used);
            self.rest_learning = self.rest_used;
        }
        // A filter that adds sound for 200 ms is wrong, as after a jump of the delay.
        let harms = self.rest_used > 1.3 * self.heard && self.rest_used > AUDIBLE;
        self.harmful = if harms { self.harmful + 1 } else { 0 };
        if self.harmful >= 20 {
            self.start_over();
        }
        self.long = (
            0.97 * self.long.0 + 0.03 * mic,
            0.97 * self.long.1 + 0.03 * used,
        );
        self.learned |= self.long.0 > 6.0 * self.long.1 && self.long.0 > AUDIBLE;
    }
}
