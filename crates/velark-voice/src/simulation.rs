//! Rooms, speakers and talkers made of numbers, to try the cleaning on. Nothing here has
//! heard a real room.
use crate::{
    codec::{Coder, Ear},
    conceal::Conceal,
    echo::Canceller,
    fft::{BLOCK, Fft, SIZE},
    process::{Gate, Processor},
    sound::{FRAME, Mixer, Packer, RATE, unpack},
    suppress::Suppressor,
};
use std::{f32::consts::TAU, ops::Range, time::Duration, time::Instant};

const SECOND: usize = RATE as usize;
/// The output lags the microphone by this.
const LATE: usize = BLOCK;

struct Rand(u64);
impl Rand {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }
    /// 0 to 1.
    fn next(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 40) as f32 / (1u64 << 24) as f32
    }
    fn between(&mut self, a: f32, b: f32) -> f32 {
        a + (b - a) * self.next()
    }
}

/// Something like speech: syllables of harmonics shaped by formants or of hiss, in phrases
/// with pauses. Silent before `from`.
fn speech(seed: u64, samples: usize, from: usize) -> Vec<f32> {
    let mut dice = Rand::new(seed);
    let mut out = vec![0.0; samples];
    let pitch = dice.between(95.0, 210.0);
    let mut at = from;
    let mut left = 6;
    while at < samples {
        let length = dice.between(0.12, 0.28) * SECOND as f32;
        let length = length as usize;
        let hiss = dice.next() < 0.2;
        let formants =
            [(300.0, 800.0), (900.0, 2200.0), (2300.0, 3200.0)].map(|(a, b)| dice.between(a, b));
        let (start, end) = (
            pitch * dice.between(0.85, 1.2),
            pitch * dice.between(0.8, 1.1),
        );
        let loud = dice.between(0.5, 1.0);
        let harmonics: Vec<(f32, f32)> = (1..40)
            .map(|h| {
                let f = h as f32 * pitch;
                let shape = formants.iter().zip([1.0, 0.6, 0.3]);
                let size: f32 = shape
                    .map(|(at, size)| size / (1.0 + ((f - at) / 120.0).powi(2)))
                    .sum();
                (h as f32, (size + 0.01) * f32::from(u8::from(f < 5000.0)))
            })
            .collect();
        let (mut phase, mut last) = (0.0_f32, 0.0);
        for i in 0..length.min(samples - at) {
            let part = i as f32 / length as f32;
            let envelope = (part * std::f32::consts::PI).sin().powf(0.6) * loud;
            let value = if hiss {
                let white = dice.next() - 0.5;
                let high = white - last;
                last = white;
                high * 0.25
            } else {
                phase += TAU * (start + (end - start) * part) / SECOND as f32;
                let sum: f32 = harmonics.iter().map(|(h, a)| a * (h * phase).sin()).sum();
                sum * 0.15
            };
            out[at + i] = value * envelope;
        }
        at += length;
        left -= 1;
        if left == 0 {
            left = dice.between(3.0, 9.0) as u32;
            at += (dice.between(0.3, 1.0) * SECOND as f32) as usize;
        }
    }
    let active: Vec<f32> = out.iter().copied().filter(|s| s.abs() > 1e-3).collect();
    let rms = (active.iter().map(|s| s * s).sum::<f32>() / active.len().max(1) as f32).sqrt();
    let gain = 0.1 / rms.max(1e-6);
    out.iter_mut()
        .for_each(|s| *s = (*s * gain).clamp(-0.9, 0.9));
    out
}

/// A room: the direct way and 300 reflections that die away within 150 ms.
fn room(seed: u64) -> Vec<(usize, f32)> {
    let mut dice = Rand::new(seed);
    let mut taps = vec![(0, 1.0)];
    for _ in 0..300 {
        let at = dice.between(24.0, 0.15 * SECOND as f32);
        // Down 60 dB in 300 ms.
        let size = (-6.9 * at / (0.3 * SECOND as f32)).exp() * 0.12;
        taps.push((at as usize, dice.between(-size, size)));
    }
    taps
}

struct Echo {
    /// How loud the speakers arrive at the microphone.
    gain: f32,
    /// Samples at which the delay, in samples, becomes something.
    delays: Vec<(usize, usize)>,
    /// How much faster one clock runs, in parts per million.
    drift: f32,
    seed: u64,
}
impl Default for Echo {
    fn default() -> Self {
        Self {
            gain: 0.5,
            delays: vec![(0, SECOND / 12)],
            drift: 0.0,
            seed: 5,
        }
    }
}
impl Echo {
    /// What the microphone hears of `far`.
    fn of(&self, far: &[f32]) -> Vec<f32> {
        // A small speaker bends the loud parts, and not the same both ways.
        let speaker: Vec<f32> = far
            .iter()
            .map(|s| (2.0 * s).tanh() / 2.0 + 0.15 * s * s)
            .collect();
        let taps = room(self.seed);
        let mut heard = vec![0.0; far.len()];
        for (at, size) in &taps {
            for (to, from) in heard[*at..].iter_mut().zip(&speaker) {
                *to += size * from * self.gain;
            }
        }
        let (mut delay, mut next) = (0, 0);
        (0..far.len())
            .map(|i| {
                if self.delays.get(next).is_some_and(|d| d.0 <= i) {
                    delay = self.delays[next].1;
                    next += 1;
                }
                let from = i as f64 * (1.0 + f64::from(self.drift) * 1e-6) - delay as f64;
                if from < 0.0 || from >= (heard.len() - 1) as f64 {
                    return 0.0;
                }
                // A windowed sinc of 16 points, as a resampler would do it.
                let (whole, part) = (from as usize, from.fract() as f32);
                if whole < 8 || whole + 9 > heard.len() {
                    return 0.0;
                }
                (0..16)
                    .map(|k| {
                        let x = std::f32::consts::PI * (k as f32 - 7.0 - part);
                        let sinc = if x == 0.0 { 1.0 } else { x.sin() / x };
                        heard[whole + k - 7] * sinc * (x / 16.0).cos().powi(2)
                    })
                    .sum()
            })
            .collect()
    }
}

/// Noise as of a fan: mostly low.
fn noise(seed: u64, samples: usize, rms: f32) -> Vec<f32> {
    let mut dice = Rand::new(seed);
    let mut low = 0.0;
    let mut out: Vec<f32> = (0..samples)
        .map(|_| {
            let white = dice.next() - 0.5;
            low = 0.9 * low + 0.1 * white;
            low + 0.15 * white
        })
        .collect();
    let gain = rms / energy(&out).sqrt() * (samples as f32).sqrt();
    out.iter_mut().for_each(|s| *s *= gain);
    out
}

fn add(signals: &[&[f32]]) -> Vec<f32> {
    (0..signals[0].len())
        .map(|i| signals.iter().map(|s| s[i]).sum::<f32>().clamp(-1.0, 1.0))
        .collect()
}
fn energy(signal: &[f32]) -> f32 {
    signal.iter().map(|s| s * s).sum()
}
fn db(a: f32, b: f32) -> f32 {
    10.0 * ((a + 1e-9) / (b + 1e-9)).log10()
}

struct Out {
    /// After the filter alone.
    linear: Vec<f32>,
    out: Vec<f32>,
    /// One for each block of 10 ms.
    speech: Vec<bool>,
}
fn run(mic: &[f32], far: &[f32]) -> Out {
    let fft = Fft::default();
    let (mut canceller, mut suppressor) = (Canceller::new(), Suppressor::new());
    let mut all = Out {
        linear: vec![],
        out: vec![],
        speech: vec![],
    };
    let mut played = far.iter().copied();
    for mic in mic.as_chunks::<BLOCK>().0 {
        let wanted = canceller.wanted(BLOCK);
        let new: Vec<f32> = played.by_ref().take(wanted).collect();
        canceller.feed(&new);
        let cancelled = canceller.process(&fft, mic);
        let (block, speech) = suppressor.process(&fft, &cancelled);
        all.linear.extend(cancelled.rest);
        all.out.extend(block);
        all.speech.push(speech);
    }
    all
}

/// The microphone as it is, turned down by 20 dB while the others talk.
fn ducked(mic: &[f32], far: &[f32]) -> Vec<f32> {
    let mut hold = 0;
    mic.iter()
        .zip(far)
        .map(|(mic, far)| {
            hold = if far.abs() > 0.01 {
                SECOND / 4
            } else {
                hold.max(1) - 1
            };
            mic * if hold > 0 { 0.1 } else { 1.0 }
        })
        .collect()
}

/// How much quieter `out` is than `mic` in `seconds`, in dB.
fn quieter(mic: &[f32], out: &[f32], seconds: Range<f32>) -> f32 {
    let at = |s: f32| (s * SECOND as f32) as usize;
    let (a, b) = (at(seconds.start), at(seconds.end).min(out.len() - LATE));
    db(energy(&mic[a..b]), energy(&out[a + LATE..b + LATE]))
}

/// Mean signal to error ratio over the frames of 20 ms in which `want` talks, in dB.
fn segmental(want: &[f32], got: &[f32], late: usize, seconds: Range<f32>) -> f32 {
    let at = |s: f32| (s * SECOND as f32) as usize;
    let mut all = vec![];
    let mut i = at(seconds.start);
    while i + FRAME <= at(seconds.end) && i + FRAME + late <= got.len() {
        let want = &want[i..i + FRAME];
        if energy(want) > FRAME as f32 * 1e-4 {
            let got = &got[i + late..i + late + FRAME];
            let wrong: f32 = want.iter().zip(got).map(|(a, b)| (a - b).powi(2)).sum();
            all.push(db(energy(want), wrong).clamp(-10.0, 35.0));
        }
        i += FRAME;
    }
    all.iter().sum::<f32>() / all.len().max(1) as f32
}

/// Seconds until the filter alone takes out 10 dB over half a second.
fn settled(mic: &[f32], linear: &[f32], from: f32) -> Option<f32> {
    let half = SECOND / 2;
    let mut at = (from * SECOND as f32) as usize;
    while at + half <= linear.len() {
        let (a, b) = (energy(&mic[at..at + half]), energy(&linear[at..at + half]));
        // Only when there is an echo to speak of.
        if a > half as f32 * 1e-5 && db(a, b) > 10.0 {
            return Some(at as f32 / SECOND as f32 + 0.5 - from);
        }
        at += SECOND / 10;
    }
    None
}

/// The share of blocks in `seconds` that count as speech.
fn said(out: &Out, seconds: Range<f32>) -> f32 {
    let blocks = &out.speech[(seconds.start * 100.0) as usize..(seconds.end * 100.0) as usize];
    blocks.iter().filter(|s| **s).count() as f32 / blocks.len() as f32
}

// ---- scenes ----

struct Result1 {
    erle: f32,
    linear: f32,
    settled: f32,
    sent: f32,
}
/// Only the others talk.
fn far_alone(echo: Echo, seconds: usize) -> Result1 {
    let far = speech(1, seconds * SECOND, 0);
    let mic = add(&[&echo.of(&far), &noise(9, far.len(), 3e-4)]);
    let out = run(&mic, &far);
    let late = seconds as f32 / 2.0..seconds as f32;
    Result1 {
        erle: quieter(&mic, &out.out, late.clone()),
        // The filter alone has no delay.
        linear: db(
            energy(&mic[mic.len() / 2..]),
            energy(&out.linear[mic.len() / 2..]),
        ),
        settled: settled(&mic, &out.linear, 0.0).unwrap_or(f32::INFINITY),
        sent: said(&out, late),
    }
}

/// The others talk all the time, from 6 s on we do too. Returns the segmental SNR of our
/// voice with cleaning, without anything and with ducking.
fn both(echo: Echo) -> [f32; 3] {
    let samples = 14 * SECOND;
    let far = speech(1, samples, 0);
    let near = speech(2, samples, 6 * SECOND);
    let mic = add(&[&echo.of(&far), &near, &noise(9, samples, 3e-4)]);
    let out = run(&mic, &far);
    [
        segmental(&near, &out.out, LATE, 6.0..14.0),
        segmental(&near, &mic, 0, 6.0..14.0),
        segmental(&near, &ducked(&mic, &far), 0, 6.0..14.0),
    ]
}

struct Noisy {
    /// How much quieter the noise is when nobody talks.
    reduced: f32,
    /// Segmental SNR before and after.
    before: f32,
    after: f32,
    sent_silent: f32,
}
fn in_noise(level: f32) -> Noisy {
    let samples = 14 * SECOND;
    let near = speech(2, samples, 4 * SECOND);
    let mic = add(&[&near, &noise(9, samples, level)]);
    let far = vec![0.0; samples];
    let out = run(&mic, &far);
    Noisy {
        reduced: quieter(&mic, &out.out, 2.0..4.0),
        before: segmental(&near, &mic, 0, 4.0..14.0),
        after: segmental(&near, &out.out, LATE, 4.0..14.0),
        sent_silent: said(&out, 2.0..4.0),
    }
}

/// How much of the talking would be sent: share of the energy of our voice that is in
/// frames which pass the gate, share of frames sent altogether, and share of frames sent
/// that were silent long before and after.
fn gated(level: f32, soft: f32) -> (f32, f32, f32) {
    let samples = 20 * SECOND;
    let mut near = speech(3, samples, 2 * SECOND);
    near.iter_mut().for_each(|s| *s *= soft);
    let mic = add(&[&near, &noise(9, samples, level)]);
    let mut processor = Processor::default();
    let mut gate = Gate::default();
    let mut sent = vec![false; samples / FRAME];
    for (n, frame) in mic.as_chunks::<FRAME>().0.iter().enumerate() {
        let frame = frame.map(|s| (s * 32767.0) as i16);
        let (clean, talks) = processor.process(&frame, &[]);
        let at = Duration::from_millis(20 * n as u64);
        gate.push(at, clean, talks, |at, _| {
            sent[at.as_millis() as usize / 20] = true;
        });
    }
    let loud: Vec<f32> = near
        .as_chunks::<FRAME>()
        .0
        .iter()
        .map(|f| energy(f))
        .collect();
    // A frame of output holds half a frame of earlier sound.
    let carried = |n: usize| sent[n] || sent.get(n + 1) == Some(&true);
    let kept: f32 = (0..loud.len())
        .filter(|&n| carried(n))
        .map(|n| loud[n])
        .sum();
    let quiet: Vec<usize> = (0..loud.len())
        .filter(|&n| {
            loud[n.saturating_sub(20)..(n + 3).min(loud.len())]
                .iter()
                .all(|e| *e < 1e-4)
        })
        .collect();
    let wasted = quiet.iter().filter(|&&n| sent[n]).count() as f32 / quiet.len().max(1) as f32;
    let all = sent.iter().filter(|s| **s).count() as f32 / sent.len() as f32;
    (kept / loud.iter().sum::<f32>(), all, wasted)
}

// ---- volume ----

struct Levelled {
    /// Loudness of the speech in the second half, dB of full scale, as it came and went out.
    came: f32,
    went: f32,
    /// The same between words.
    noise_came: f32,
    noise_went: f32,
    /// Highest and lowest gain in the second half.
    swing: f32,
    /// Seconds until the gain is within 3 dB of where it ends.
    found: f32,
    peak: f32,
}

/// The whole cleaning on a microphone that is `mic` dB off, with noise under it.
fn levelled(seed: u64, mic: f32) -> Levelled {
    let samples = 30 * SECOND;
    let scale = 10f32.powf(mic / 20.0);
    let near: Vec<f32> = speech(seed, samples, SECOND)
        .iter()
        .map(|s| s * scale)
        .collect();
    let heard = add(&[&near, &noise(9, samples, 1e-3 * scale)]);
    let mut processor = Processor::default();
    let (mut out, mut gains) = (vec![], vec![]);
    for frame in heard.as_chunks::<FRAME>().0 {
        let frame = frame.map(|s| (s * 32767.0) as i16);
        let (clean, _) = processor.process(&frame, &[]);
        out.extend(clean.map(|s| f32::from(s) / 32768.0));
        gains.push(processor.gain());
    }
    let loud = |s: &[f32]| energy(s) / s.len() as f32;
    let floor = 0.01 * scale * scale * 0.01;
    let blocks = near.len() / BLOCK;
    let (mut came, mut went, mut n) = (0.0, 0.0, 0);
    let (mut noise_came, mut noise_went, mut quiet) = (0.0, 0.0, 0);
    for b in blocks / 2..blocks - 1 {
        let at = b * BLOCK..(b + 1) * BLOCK;
        let late = at.start + LATE..at.end + LATE;
        if loud(&near[at.clone()]) > floor {
            came += loud(&heard[at]);
            went += loud(&out[late]);
            n += 1;
        } else if loud(
            &near[at.start.saturating_sub(SECOND / 5)..(at.end + SECOND / 10).min(near.len())],
        ) == 0.0
        {
            noise_came += loud(&heard[at]);
            noise_went += loud(&out[late]);
            quiet += 1;
        }
    }
    let last = &gains[gains.len() / 2..];
    let end = gains[gains.len() - 1];
    let far_off = gains.iter().rposition(|g| (g - end).abs() > 3.0);
    Levelled {
        came: db(came / n as f32, 1.0),
        went: db(went / n as f32, 1.0),
        noise_came: db(noise_came / quiet.max(1) as f32, 1.0),
        noise_went: db(noise_went / quiet.max(1) as f32, 1.0),
        swing: last.iter().fold(f32::MIN, |a, g| a.max(*g))
            - last.iter().fold(f32::MAX, |a, g| a.min(*g)),
        found: far_off.map_or(0.0, |i| (i + 1) as f32 * 0.02 - 1.0),
        peak: out.iter().fold(0.0, |a, s| a.max(s.abs())),
    }
}

const MICROPHONES: [f32; 6] = [-24.0, -18.0, -12.0, -6.0, 0.0, 10.0];

fn spread(levels: &[f32]) -> f32 {
    levels.iter().fold(f32::MIN, |a, l| a.max(*l)) - levels.iter().fold(f32::MAX, |a, l| a.min(*l))
}

#[test]
fn microphones_far_apart_come_out_alike() {
    let all = MICROPHONES.map(|mic| levelled(2, mic));
    let came = spread(&all.each_ref().map(|l| l.came));
    let went = spread(&all.each_ref().map(|l| l.went));
    assert!(came > 30.0 && went < 8.0, "{came} dB apart, then {went}");
    for l in &all {
        assert!(l.swing < 6.0, "it pumps: {} dB", l.swing);
        assert!(l.peak < 0.901, "{}", l.peak);
        assert!(l.noise_went < -50.0, "noise at {} dB", l.noise_went);
    }
}

#[test]
fn the_echo_on_a_quiet_microphone_is_not_turned_up_and_sent() {
    // Somebody with a quiet microphone talks, then only listens, over speakers.
    let samples = 40 * SECOND;
    let mut near: Vec<f32> = speech(2, samples, SECOND).iter().map(|s| s * 0.1).collect();
    near[20 * SECOND..].fill(0.0);
    let far = speech(1, samples, 0);
    let echo = Echo {
        gain: 0.1,
        ..Echo::default()
    };
    let mic = add(&[&echo.of(&far), &near, &noise(9, samples, 1e-4)]);
    let mut processor = Processor::default();
    let mut played = far.iter().copied();
    let (mut before, mut sent, mut frames) = (0.0, 0, 0);
    let mut gate = Gate::default();
    for (n, frame) in mic.as_chunks::<FRAME>().0.iter().enumerate() {
        let new: Vec<f32> = played.by_ref().take(processor.wanted()).collect();
        // Nothing comes from the others while we find our own volume.
        let new = if n < 500 { vec![0.0; new.len()] } else { new };
        let mic = frame.map(|s| (s * 32767.0) as i16);
        let (clean, talks) = processor.process(&mic, &new);
        if n == 999 {
            before = processor.gain();
        }
        gate.push(Duration::ZERO, clean, talks, |_, _| {
            if n >= 1100 {
                sent += 1;
            }
        });
        frames += usize::from(n >= 1100);
    }
    assert!(before > 10.0, "a quiet microphone: {before} dB");
    let after = processor.gain();
    assert!((after - before).abs() < 3.0, "{before} to {after} dB");
    assert!(sent * 20 < frames, "{sent} of {frames} frames of echo sent");
}

/// `cargo test --release -p velark-voice volume_report -- --ignored --nocapture`
#[test]
#[ignore = "prints the numbers"]
fn volume_report() {
    let mut spreads = [vec![], vec![]];
    for seed in [2, 3, 4, 5, 6, 7] {
        let all = MICROPHONES.map(|mic| levelled(seed, mic));
        for (mic, l) in MICROPHONES.iter().zip(&all) {
            println!(
                "voice {seed} mic {mic:+4}: speech {:6.1} -> {:6.1} dB, noise {:6.1} -> {:6.1} dB, \
                 found in {:4.1} s, swing {:3.1} dB, peak {:.2}",
                l.came, l.went, l.noise_came, l.noise_went, l.found, l.swing, l.peak
            );
        }
        spreads[0].extend(all.each_ref().map(|l| l.came));
        spreads[1].extend(all.each_ref().map(|l| l.went));
    }
    println!(
        "all voices and microphones: {:.1} dB apart before, {:.1} after",
        spread(&spreads[0]),
        spread(&spreads[1])
    );
}

// ---- lost frames ----

#[derive(Clone, Copy, Debug, PartialEq)]
enum Cover {
    Silence,
    /// The last frame again, half as loud each time, as it was before.
    Repeat,
    Pitch,
}

/// Which frames are lost: a share of them one by one, or in runs of 2 or 3.
fn lost(seed: u64, frames: usize, share: f32, bursts: bool) -> Vec<bool> {
    let mut dice = Rand::new(seed);
    let mut lost = vec![false; frames];
    let mut i = 2;
    while i < frames {
        let run = if bursts {
            2 + (dice.next() < 0.5) as usize
        } else {
            1
        };
        // A run starts seldom enough for `share` of the frames to be lost.
        if dice.next() < share / if bursts { 2.5 } else { 1.0 } {
            lost[i..(i + run).min(frames)].fill(true);
            i += run;
        }
        i += 1;
    }
    lost
}

fn cover(speech: &[f32], lost: &[bool], how: Cover) -> Vec<f32> {
    let mut out = vec![];
    let mut conceal = Conceal::default();
    let (mut last, mut again) = ([0.0; FRAME], 0);
    for (frame, lost) in speech.as_chunks::<FRAME>().0.iter().zip(lost) {
        again = if *lost { again + 1 } else { 0 };
        match how {
            Cover::Pitch if *lost => out.extend((0..FRAME).map(|_| conceal.fake())),
            Cover::Pitch => out.extend(frame.iter().map(|s| conceal.real(*s))),
            _ if !*lost => {
                out.extend(frame);
                last = *frame;
            }
            Cover::Repeat if again <= 3 => {
                out.extend(last.map(|s| s * 0.5_f32.powi(again)));
            }
            _ => out.extend([0.0; FRAME]),
        }
    }
    out
}

/// How far the spectra of two frames of 20 ms are apart, 100 Hz to 7 kHz, in dB. What is
/// 40 dB under the peak of the wanted one does not count.
fn spectral_distance(fft: &Fft, want: &[f32], got: &[f32]) -> f32 {
    let spectrum = |signal: &[f32]| {
        let windowed: [f32; SIZE] = std::array::from_fn(|i| {
            signal[i] * (std::f32::consts::PI * (i as f32 + 0.5) / SIZE as f32).sin()
        });
        fft.forward(&windowed)
    };
    let (want, got) = (spectrum(want), spectrum(got));
    let floor = want.iter().map(|c| c.power()).fold(0.0, f32::max) * 1e-4;
    let bins = 2..141;
    let n = bins.len() as f32;
    let sum: f32 = bins
        .map(|f| db_of((want[f].power() + floor) / (got[f].power() + floor)).powi(2))
        .sum();
    (sum / n).sqrt()
}
fn db_of(ratio: f32) -> f32 {
    10.0 * ratio.log10()
}

/// Spectral distance and signal to error ratio, both in dB, over `seeds` voices of 8 s.
/// The means are over windows of 20 ms every 10 ms that hold speech and touch a lost frame
/// or the join after it, so that a jump at a join counts.
fn covered(how: Cover, share: f32, bursts: bool, rough: bool, seeds: u64) -> (f32, f32) {
    let fft = Fft::default();
    let (mut far, mut snr, mut n) = (0.0, 0.0, 0);
    for seed in 0..seeds {
        let mut voice = speech(100 + seed, 8 * SECOND, 0);
        if rough {
            voice = unsteady(seed, &voice);
        }
        let lost = lost(seed + 1, voice.len() / FRAME, share, bursts);
        let got = cover(&voice, &lost, how);
        let gone = |i: usize| lost.get(i / FRAME) == Some(&true);
        for at in (0..got.len() - SIZE).step_by(BLOCK) {
            let want = &voice[at..at + SIZE];
            let touched = gone(at) || gone(at + SIZE - 1) || (at >= BLOCK && gone(at - BLOCK));
            if touched && energy(want) > FRAME as f32 * 1e-4 {
                let got = &got[at..at + SIZE];
                let wrong: f32 = want.iter().zip(got).map(|(a, b)| (a - b).powi(2)).sum();
                far += spectral_distance(&fft, want, got);
                snr += db(energy(want), wrong).clamp(-10.0, 35.0);
                n += 1;
            }
        }
    }
    (far / n as f32, snr / n as f32)
}

/// Less like a machine: the pitch trembles by 3 % and there is breath, 20 dB under.
fn unsteady(seed: u64, voice: &[f32]) -> Vec<f32> {
    let mut dice = Rand::new(seed + 500);
    let (mut at, mut drift) = (0.0_f64, 0.0_f32);
    (0..voice.len())
        .map(|_| {
            drift = 0.999 * drift + 0.001 * (dice.next() - 0.5);
            at += 1.0 + f64::from((drift * 2.0).clamp(-0.03, 0.03));
            let (i, part) = (at as usize, at.fract() as f32);
            let s = |i: usize| voice.get(i).copied().unwrap_or(0.0);
            let value = s(i) + part * (s(i + 1) - s(i));
            value * (1.0 + 0.3 * (dice.next() - 0.5))
        })
        .collect()
}

const LOSSES: [(&str, f32, bool); 4] = [
    ("2 % random", 0.02, false),
    ("5 % random", 0.05, false),
    ("10 % random", 0.10, false),
    ("10 % in runs of 2-3", 0.10, true),
];

#[test]
fn lost_frames_are_hidden_better_than_by_silence_or_repeating() {
    for (name, share, bursts) in LOSSES {
        for rough in [false, true] {
            let [silence, repeat, pitch] = [Cover::Silence, Cover::Repeat, Cover::Pitch]
                .map(|how| covered(how, share, bursts, rough, 12).0);
            assert!(
                pitch < repeat - if bursts { 0.6 } else { 0.1 } && pitch < silence - 1.5,
                "{name}, rough {rough}: {pitch} dB, repeating {repeat}, silence {silence}"
            );
        }
    }
}

/// `cargo test --release -p velark-voice hidden_loss -- --ignored --nocapture`
#[test]
#[ignore = "prints the numbers"]
fn hidden_loss_report() {
    for rough in [false, true] {
        for (name, share, bursts) in LOSSES {
            for how in [Cover::Silence, Cover::Repeat, Cover::Pitch] {
                let (far, snr) = covered(how, share, bursts, rough, 60);
                println!(
                    "rough {rough:5} {name:20} {how:8?}: distance {far:5.2} dB, SNR {snr:5.2} dB"
                );
            }
        }
    }
    // What a gap costs the audio callback: the search at its start.
    let mut conceal = Conceal::default();
    let voice = speech(1, SECOND, 0);
    voice.iter().for_each(|s| {
        conceal.real(*s);
    });
    let mut times: Vec<_> = (0..1000)
        .map(|_| {
            let start = Instant::now();
            conceal.cut();
            std::hint::black_box(&mut conceal);
            start.elapsed()
        })
        .collect();
    times.sort();
    println!(
        "start of a gap: median {:?}, 99 % {:?}",
        times[500], times[990]
    );
}

// ---- tests ----

/// A call through the mixer, whose sound card asks for samples up to 20 ms early or late, as
/// real ones do. Returns by how many dB the echo got quieter in each part of `seconds`.
fn call(minutes: usize, drift: f32, seconds: usize) -> Vec<f32> {
    let samples = minutes * 60 * SECOND;
    let far = speech(1, samples + SECOND, 0);
    let echo = Echo {
        drift,
        delays: vec![(0, SECOND / 10)],
        ..Echo::default()
    };
    let mic = add(&[&echo.of(&far), &noise(9, far.len(), 3e-4)]);
    let mut frames = far.as_chunks::<FRAME>().0.iter().zip(0..);
    let (mut mixer, mut processor) = (Mixer::default(), Processor::default());
    let (mut dice, mut played, mut out) = (Rand::new(77), 0, vec![]);
    for (n, mic) in mic[..samples].as_chunks::<FRAME>().0.iter().enumerate() {
        let now = ((n + 1) * FRAME) as f64 * (1.0 + f64::from(drift) * 1e-6);
        let asked = now + f64::from(dice.between(0.0, FRAME as f32));
        while played < asked as usize {
            if played % FRAME == 0 {
                // Two at first, then always two ahead.
                for _ in 0..if played == 0 { 2 } else { 1 } {
                    let (frame, number) = frames.next().unwrap();
                    mixer.add((), number, frame.map(|s| (s * 32767.0) as i16));
                }
            }
            mixer.next_sample();
            played += 1;
        }
        let far = mixer.take_played(processor.wanted());
        let (frame, _) = processor.process(&mic.map(|s| (s * 32767.0) as i16), &far);
        out.extend(frame.map(|s| f32::from(s) / 32768.0));
    }
    (0..minutes * 60 / seconds)
        .map(|part| {
            let part = (part * seconds) as f32;
            quieter(&mic, &out, part..part + seconds as f32)
        })
        .collect()
}

#[test]
fn uneven_sound_cards_do_not_disturb_it() {
    let parts = call(1, 50.0, 10);
    assert!(parts[2..].iter().all(|db| *db > 14.0), "{parts:.1?}");
}

/// In release: `cargo test --release -p velark-voice long_call -- --ignored --nocapture`.
#[test]
#[ignore = "takes a while"]
fn a_long_call_stays_clean() {
    let calls = [-80.0, 0.0, 80.0].map(|drift| std::thread::spawn(move || call(20, drift, 30)));
    for call in calls {
        let parts = call.join().unwrap();
        println!("{parts:.0?}");
        assert!(parts[1..].iter().all(|db| *db > 12.0));
    }
}

#[test]
fn the_echo_of_the_others_is_taken_out_and_not_sent() {
    let r = far_alone(Echo::default(), 12);
    assert!(r.settled < 3.0, "settled after {} s", r.settled);
    assert!(r.linear > 14.0, "the filter alone: {} dB", r.linear);
    assert!(r.erle > 24.0, "{} dB", r.erle);
    assert!(r.sent < 0.03, "{} of the echo counts as speech", r.sent);
}

#[test]
fn any_delay_of_the_sound_cards_is_found() {
    for milliseconds in [10, 150, 250] {
        let echo = Echo {
            delays: vec![(0, milliseconds * SECOND / 1000)],
            ..Echo::default()
        };
        let r = far_alone(echo, 12);
        assert!(r.linear > 11.0, "{milliseconds} ms: {} dB", r.linear);
        assert!(r.erle > 21.0, "{milliseconds} ms: {} dB", r.erle);
    }
}

#[test]
fn clocks_that_drift_apart_are_followed() {
    for drift in [-100.0, 100.0] {
        let echo = Echo {
            drift,
            delays: vec![(0, SECOND / 10)],
            ..Echo::default()
        };
        let r = far_alone(echo, 30);
        // Without stretching the sound of the speakers this is under 7 dB.
        assert!(r.linear > 11.0, "{drift} ppm: {} dB", r.linear);
        assert!(r.erle > 14.0, "{drift} ppm: {} dB", r.erle);
        assert!(r.sent < 0.05, "{drift} ppm: {} sent", r.sent);
    }
}

#[test]
fn a_delay_that_jumps_is_found_again() {
    let echo = Echo {
        delays: vec![(0, SECOND / 12), (8 * SECOND, SECOND / 5)],
        ..Echo::default()
    };
    let far = speech(1, 18 * SECOND, 0);
    let mic = add(&[&echo.of(&far), &noise(9, far.len(), 3e-4)]);
    let out = run(&mic, &far);
    let again = settled(&mic, &out.linear, 8.3).expect("never again");
    assert!(again < 4.0, "settled again after {again} s");
    let after = quieter(&mic, &out.out, 13.0..18.0);
    assert!(after > 21.0, "{after} dB");
    // At no time much louder than without any of this.
    for (mic, out) in mic
        .chunks(SECOND / 2)
        .zip(out.out[LATE..].chunks(SECOND / 2))
    {
        assert!(energy(out) <= 1.2 * energy(mic) + 1e-3);
    }
}

#[test]
fn our_voice_gets_through_while_the_others_talk() {
    let [clean, raw, ducking] = both(Echo::default());
    assert!(clean > raw + 4.0, "{clean} dB, {raw} dB untouched");
    assert!(clean > ducking + 2.0, "{clean} dB, {ducking} dB ducked");
}

#[test]
fn with_headphones_nothing_is_turned_down() {
    let far = speech(1, 14 * SECOND, 0);
    let near = speech(2, 14 * SECOND, 6 * SECOND);
    let mic = add(&[&near, &noise(9, far.len(), 3e-4)]);
    let out = run(&mic, &far);
    let loss = quieter(&mic, &out.out, 6.0..14.0);
    assert!(loss < 1.0, "our voice lost {loss} dB");
    let snr = segmental(&near, &out.out, LATE, 6.0..14.0);
    assert!(snr > 9.0, "{snr} dB");
}

#[test]
fn noise_is_turned_down_and_speech_stays() {
    let r = in_noise(0.01);
    assert!(r.reduced > 12.0, "noise {} dB quieter", r.reduced);
    assert!(r.after > r.before + 2.0, "{} from {}", r.after, r.before);
    assert!(r.sent_silent < 0.05, "{}", r.sent_silent);
}

#[test]
fn silence_is_not_sent_and_words_are_not_cut() {
    for (level, soft) in [(3e-4, 1.0), (0.01, 1.0), (3e-4, 0.15)] {
        let (kept, all, wasted) = gated(level, soft);
        assert!(kept > 0.98, "noise {level}, voice {soft}: kept {kept}");
        assert!(wasted < 0.1, "noise {level}, voice {soft}: wasted {wasted}");
        assert!(all < 0.9, "{all}");
    }
}

#[test]
fn nothing_the_room_does_makes_it_howl() {
    // Echo louder than what was played, the path changing all the time, both clipped.
    let far = speech(1, 10 * SECOND, 0);
    let mut mic = vec![0.0; far.len()];
    for (part, seed) in [(0, 5), (1, 6), (2, 7), (3, 8), (4, 9)] {
        let echo = Echo {
            gain: if part % 2 == 0 { 4.0 } else { -3.0 },
            seed,
            ..Echo::default()
        };
        let range = part * 2 * SECOND..(part + 1) * 2 * SECOND;
        mic[range.clone()].copy_from_slice(&echo.of(&far)[range]);
    }
    let mic = add(&[&mic]);
    let out = run(&mic, &far);
    assert!(out.out.iter().all(|s| s.is_finite()));
    for (mic, out) in mic
        .chunks(SECOND / 2)
        .zip(out.out[LATE..].chunks(SECOND / 2))
    {
        assert!(energy(out) <= 1.3 * energy(mic) + 1e-3);
    }
}

#[test]
fn an_echo_that_vanishes_is_not_played_back_at_us() {
    // As when headphones are plugged in: the filter knows an echo that is no longer there.
    let far = speech(1, 10 * SECOND, 0);
    let mut mic = Echo::default().of(&far);
    mic[6 * SECOND..].fill(0.0);
    let mic = add(&[&mic, &noise(9, far.len(), 3e-4)]);
    let out = run(&mic, &far);
    for (mic, rest) in mic.chunks(BLOCK).zip(out.linear.chunks(BLOCK)) {
        assert!(energy(rest) <= 1.5 * energy(mic) + 1e-4, "{}", energy(rest));
    }
}

/// `cargo test --release -p velark-voice report -- --ignored --nocapture`
#[test]
#[ignore = "prints the numbers"]
fn report() {
    let line = |name: &str, r: Result1| {
        println!(
            "{name:24} ERLE {:5.1} dB, filter alone {:5.1} dB, settled {:4.1} s, echo sent {:.3}",
            r.erle, r.linear, r.settled, r.sent
        );
    };
    for ms in [10, 40, 80, 150, 250] {
        let echo = Echo {
            delays: vec![(0, ms * SECOND / 1000)],
            ..Echo::default()
        };
        line(&format!("delay {ms} ms"), far_alone(echo, 12));
    }
    for gain in [0.1, 1.5] {
        let echo = Echo {
            gain,
            ..Echo::default()
        };
        line(&format!("echo gain {gain}"), far_alone(echo, 12));
    }
    for drift in [-100.0, -30.0, 30.0, 100.0] {
        let echo = Echo {
            drift,
            ..Echo::default()
        };
        line(&format!("drift {drift} ppm"), far_alone(echo, 30));
    }
    let echo = Echo {
        delays: vec![(0, SECOND / 12), (8 * SECOND, SECOND / 5)],
        ..Echo::default()
    };
    let far = speech(1, 18 * SECOND, 0);
    let mic = add(&[&echo.of(&far), &noise(9, far.len(), 3e-4)]);
    let out = run(&mic, &far);
    println!(
        "jump 80 to 200 ms: settled again after {:?} s",
        settled(&mic, &out.linear, 8.3)
    );
    for gain in [0.15, 0.5, 1.5] {
        let echo = Echo {
            gain,
            ..Echo::default()
        };
        let [clean, raw, ducking] = both(echo);
        println!(
            "both talk, echo {gain}: cleaned {clean:5.1} dB, untouched {raw:5.1}, ducked {ducking:5.1}"
        );
    }
    for level in [0.003, 0.01, 0.03] {
        let r = in_noise(level);
        println!(
            "noise {level}: {:5.1} dB quieter, speech {:5.1} -> {:5.1} dB, silent blocks sent {:.3}",
            r.reduced, r.before, r.after, r.sent_silent
        );
    }
    for (level, soft) in [(3e-4, 1.0), (0.01, 1.0), (0.03, 1.0), (3e-4, 0.15)] {
        let (kept, all, wasted) = gated(level, soft);
        println!(
            "noise {level}, voice {soft}: kept {kept:.4} of speech, sent {all:.2}, of silence {wasted:.3}"
        );
    }
    let far = speech(1, 20 * SECOND, 0);
    let mic = add(&[&Echo::default().of(&far), &speech(2, far.len(), 0)]);
    let mut processor = Processor::default();
    let mut times = vec![];
    let mut played = far.iter().copied();
    for mic in mic.as_chunks::<FRAME>().0 {
        let mic = mic.map(|s| (s * 32767.0) as i16);
        let new: Vec<f32> = played.by_ref().take(processor.wanted()).collect();
        let start = Instant::now();
        std::hint::black_box(processor.process(&mic, &new));
        times.push(start.elapsed());
    }
    times.sort();
    println!(
        "per frame of 20 ms: median {:?}, 99 % {:?}, worst {:?}",
        times[times.len() / 2],
        times[times.len() * 99 / 100],
        times[times.len() - 1]
    );
}

// ---- packing ----

/// Spectral distance over all speech, with lost frames filled as when played.
fn packed(share: f32, listeners: Option<usize>, voices: u64) -> f32 {
    let fft = Fft::default();
    let (mut far, mut n) = (0.0, 0);
    for seed in 0..voices {
        let voice = unsteady(seed, &speech(100 + seed, 8 * SECOND, 0));
        let lost = lost(seed + 1, voice.len() / FRAME, share, false);
        let (mut packer, mut coder) = (Packer::default(), Coder::new().unwrap());
        let mut ear = Ear::new(0).unwrap();
        let mut got = vec![];
        for (i, frame) in voice.as_chunks::<FRAME>().0.iter().enumerate() {
            let frame = frame.map(|s| (s.clamp(-1.0, 1.0) * 32767.0) as i16);
            let heard = match listeners {
                None => unpack(&packer.pack(&frame)),
                Some(listeners) => {
                    let small = coder.pack(&frame, listeners).unwrap();
                    if lost[i] {
                        Some([0; FRAME])
                    } else {
                        ear.unpack(i as u32, &small)
                    }
                }
            };
            got.extend(heard.unwrap().map(|s| f32::from(s) / 32768.0));
        }
        let got = cover(&got, &lost, Cover::Pitch);
        // What Opus adds as delay.
        let late = if listeners.is_some() { 60 } else { 0 };
        for at in (0..voice.len() - SIZE - late).step_by(BLOCK) {
            let want = &voice[at..at + SIZE];
            if energy(want) > FRAME as f32 * 1e-4 {
                far += spectral_distance(&fft, want, &got[at + late..at + late + SIZE]);
                n += 1;
            }
        }
    }
    far / n as f32
}

#[test]
fn the_smaller_packing_is_no_farther_from_the_voice() {
    let (plain, small) = (packed(0.0, None, 2), packed(0.0, Some(1), 2));
    assert!(small < plain, "{small} dB, was {plain} dB");
}

/// `cargo test --release -p velark-voice packing_report -- --ignored --nocapture`
#[test]
#[ignore = "prints the numbers"]
fn packing_report() {
    for share in [0.0, 0.03, 0.1] {
        let [plain, few, many] = [None, Some(1), Some(8)].map(|to| packed(share, to, 12));
        println!("lost {share}: ADPCM {plain:.2}, 64 kbit/s {few:.2}, 40 kbit/s {many:.2} dB");
    }
}
