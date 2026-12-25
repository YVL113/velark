//! Everything about sound that needs no device: rates, packing, and playing several voices.
use crate::{conceal::Conceal, level::Limiter};
use std::collections::{HashMap, VecDeque};

/// Samples a second on the wire. Enough for clear speech.
pub const RATE: u32 = 24_000;
/// 20 ms.
pub const FRAME: usize = 480;
/// Bytes of a packed frame: first sample, step index, 4 bits a sample.
pub const PACKED: usize = 3 + FRAME / 2;

/// Start to play a voice when this much of it waits, to ride out uneven callbacks.
const START: usize = 2 * FRAME;
/// The clocks of two sound cards differ. More than `MOST` is cut back to `START`.
const MOST: usize = 6 * FRAME;
/// Samples that were played and are remembered for the echo canceller.
const REMEMBERED: usize = 5 * FRAME;
/// Fewer frames than `START` are played anyway after waiting this long, as a single frame
/// before a pause would otherwise wait for the next word.
const PATIENCE: usize = 4 * FRAME;
/// Samples over which a removed voice dies away, 2 ms. Somebody who mutes is gone at once,
/// but without a click.
const LEAVING: u32 = 48;
/// How much louder than it came a voice can be played.
pub const LOUDEST: f32 = 2.0;
/// A new volume is reached in about 10 ms.
const TURNING: f32 = 1.0 / 240.0;
/// Frames in a row that are made up when they are missing. `Conceal` fades out over these.
const MADE_UP: u32 = 3;

// ---- IMA ADPCM ----

const STEPS: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];

#[derive(Clone, Copy, Default)]
struct Adpcm {
    sample: i32,
    index: i32,
}
impl Adpcm {
    fn step(&mut self, code: u8) -> i16 {
        let step = STEPS[self.index as usize];
        let mut change = step >> 3;
        for (bit, part) in [(4, step), (2, step >> 1), (1, step >> 2)] {
            if code & bit != 0 {
                change += part;
            }
        }
        let change = if code & 8 != 0 { -change } else { change };
        self.sample = (self.sample + change).clamp(-32768, 32767);
        let turn = [-1, -1, -1, -1, 2, 4, 6, 8][usize::from(code & 7)];
        self.index = (self.index + turn).clamp(0, 88);
        self.sample as i16
    }
    fn code(&mut self, sample: i16) -> u8 {
        let mut left = i32::from(sample) - self.sample;
        let mut code = if left < 0 { 8 } else { 0 };
        left = left.abs();
        let mut step = STEPS[self.index as usize];
        for bit in [4, 2, 1] {
            if left >= step {
                code |= bit;
                left -= step;
            }
            step >>= 1;
        }
        self.step(code);
        code
    }
}

/// Packs frames to a quarter. Every frame can be read without the ones before it.
#[derive(Default)]
pub struct Packer(Adpcm);
impl Packer {
    pub fn pack(&mut self, frame: &[i16; FRAME]) -> [u8; PACKED] {
        let mut out = [0; PACKED];
        out[..2].copy_from_slice(&(self.0.sample as i16).to_be_bytes());
        out[2] = self.0.index as u8;
        for (byte, pair) in out[3..].iter_mut().zip(frame.as_chunks::<2>().0) {
            *byte = self.0.code(pair[0]) << 4;
            *byte |= self.0.code(pair[1]);
        }
        out
    }
}

/// `None` if it is no frame. It comes from another person's computer.
pub fn unpack(data: &[u8]) -> Option<[i16; FRAME]> {
    let data = <&[u8; PACKED]>::try_from(data).ok()?;
    let mut state = Adpcm {
        sample: i32::from(i16::from_be_bytes([data[0], data[1]])),
        index: i32::from(data[2]),
    };
    if state.index > 88 {
        return None;
    }
    let mut out = [0; FRAME];
    for (pair, byte) in out.as_chunks_mut::<2>().0.iter_mut().zip(&data[3..]) {
        pair[0] = state.step(byte >> 4);
        pair[1] = state.step(byte & 15);
    }
    Some(out)
}

// ---- changing the rate ----

/// Turns samples of one rate into another. Averages when it leaves samples out, so that high
/// tones do not come back as noise.
pub struct Resampler {
    /// Input samples per output sample.
    ratio: f64,
    /// How far the next output is beyond `last`, in input samples.
    at: f64,
    last: f32,
    sum: f64,
    weight: f64,
}
impl Resampler {
    pub fn new(from: u32, to: u32) -> Self {
        Self {
            ratio: f64::from(from) / f64::from(to),
            at: 1.0,
            last: 0.0,
            sum: 0.0,
            weight: 0.0,
        }
    }
    pub fn push(&mut self, sample: f32, mut out: impl FnMut(f32)) {
        if self.ratio > 1.0 {
            let mut rest = 1.0;
            // Every output is the mean of `ratio` input samples.
            while self.weight + rest >= self.ratio {
                let part = self.ratio - self.weight;
                out(((self.sum + f64::from(sample) * part) / self.ratio) as f32);
                rest -= part;
                (self.sum, self.weight) = (0.0, 0.0);
            }
            self.sum += f64::from(sample) * rest;
            self.weight += rest;
            return;
        }
        while self.at <= 1.0 {
            out(self.last + (sample - self.last) * self.at as f32);
            self.at += self.ratio;
        }
        self.at -= 1.0;
        self.last = sample;
    }
}

/// Cuts what a microphone delivers into frames.
pub struct Cutter {
    resampler: Resampler,
    frame: Vec<i16>,
}
impl Cutter {
    pub fn new(rate: u32) -> Self {
        Self {
            resampler: Resampler::new(rate, RATE),
            frame: Vec::with_capacity(FRAME),
        }
    }
    pub fn push(&mut self, sample: f32, mut ready: impl FnMut([i16; FRAME])) {
        let frame = &mut self.frame;
        self.resampler.push(sample, |s| {
            frame.push((s.clamp(-1.0, 1.0) * 32767.0) as i16);
            if let Ok(full) = <[i16; FRAME]>::try_from(&frame[..]) {
                ready(full);
                frame.clear();
            }
        });
    }
}

// ---- chimes ----

/// A short, quiet sound that tells this computer of something. It is made here and only
/// played here: see `Mixer::ring`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chime {
    Joined,
    Left,
    Message,
}
/// Samples of one note, 80 ms.
const NOTE: usize = RATE as usize * 8 / 100;
/// As loud as quiet speech.
const CHIME_LOUD: f32 = 0.08;
impl Chime {
    /// Who comes goes up, who goes goes down.
    fn notes(self) -> &'static [f32] {
        match self {
            Self::Joined => &[523.25, 783.99],
            Self::Left => &[783.99, 523.25],
            Self::Message => &[880.0],
        }
    }
    /// Sample number `at`, or `None` once it is over.
    fn sample(self, at: usize) -> Option<f32> {
        let hertz = *self.notes().get(at / NOTE)?;
        let at = (at % NOTE) as f32;
        // In over 5 ms and out over 25 ms, so that nothing clicks.
        let edge = (at / 120.0).min((NOTE as f32 - at) / 600.0).min(1.0);
        let turn = std::f32::consts::TAU * hertz / RATE as f32;
        Some((turn * at).sin() * edge * CHIME_LOUD)
    }
}

// ---- playing ----

struct Voice {
    /// `None` where a frame was lost.
    waiting: VecDeque<Option<f32>>,
    playing: bool,
    /// Fills what is missing, so that nothing jumps.
    conceal: Conceal,
    number: u32,
    /// Samples that passed since a frame came while not playing.
    waited: usize,
    /// Once removed, how many samples are left to fade out over.
    leaving: Option<u32>,
    /// What the listener chose, and what is on its way there so that nothing clicks.
    volume: f32,
    applied: f32,
}

/// Mixes everybody who talks. `K` names a voice.
pub struct Mixer<K> {
    voices: HashMap<K, Voice>,
    /// Keeps several loud voices from clipping. Before `played`, which has to be what the
    /// speakers get for the echo canceller.
    limiter: Limiter,
    /// The chime that sounds, and how far it is.
    chime: Option<(Chime, usize)>,
    /// Whether all voices are silenced, and how much of them is still heard.
    deaf: bool,
    hearing: f32,
    /// The newest samples that were played, not yet taken.
    played: VecDeque<f32>,
    taken: bool,
}
impl<K> Default for Mixer<K> {
    fn default() -> Self {
        Self {
            voices: HashMap::new(),
            limiter: Limiter::default(),
            chime: None,
            deaf: false,
            hearing: 1.0,
            // So that the audio callback never has to grow it.
            played: VecDeque::with_capacity(REMEMBERED),
            taken: false,
        }
    }
}
impl<K: std::hash::Hash + Eq> Mixer<K> {
    pub fn add(&mut self, who: K, number: u32, frame: [i16; FRAME]) {
        self.sweep();
        let voice = self.voices.entry(who).or_insert_with(|| Voice {
            waiting: VecDeque::new(),
            playing: false,
            conceal: Conceal::default(),
            number: number.wrapping_sub(1),
            waited: 0,
            leaving: None,
            volume: 1.0,
            applied: 1.0,
        });
        (voice.waited, voice.leaving) = (0, None);
        let missing = number.wrapping_sub(voice.number).wrapping_sub(1);
        // After a longer gap it has run dry, and there is nothing to bridge.
        if voice.playing && missing <= MADE_UP {
            let lost = missing as usize * FRAME;
            voice.waiting.extend(std::iter::repeat_n(None, lost));
        }
        voice.number = number;
        voice
            .waiting
            .extend(frame.iter().map(|s| Some(f32::from(*s) / 32768.0)));
        if voice.waiting.len() > MOST {
            voice.waiting.drain(..voice.waiting.len() - START);
            voice.conceal.cut();
        }
    }
    /// Play this voice louder or quieter from now on: 0 is silence, 1 as it came.
    pub fn set_volume(&mut self, who: &K, volume: f32) {
        if let Some(voice) = self.voices.get_mut(who) {
            voice.volume = if volume.is_finite() {
                volume.clamp(0.0, LOUDEST)
            } else {
                1.0
            };
            if !voice.playing {
                voice.applied = voice.volume;
            }
        }
    }
    /// What waits of this voice is dropped, and what sounds of it fades out.
    pub fn remove(&mut self, who: &K) {
        self.sweep();
        if let Some(voice) = self.voices.get_mut(who) {
            voice.waiting.clear();
            voice.leaving.get_or_insert(LEAVING);
        }
    }
    /// Free the removed voices that have faded, or that nobody plays: without speakers they
    /// would stay for ever. Never in the audio callback.
    fn sweep(&mut self) {
        let gone = |v: &Voice| matches!(v.leaving, Some(0 | LEAVING));
        self.voices.retain(|_, v| !gone(v));
    }
    pub fn clear(&mut self) {
        self.voices.clear();
    }
    /// Sound `chime` with the voices. It is part of what `take_played` gives, so the echo
    /// canceller keeps it out of what the others hear. One at a time: while one sounds,
    /// another is dropped.
    pub fn ring(&mut self, chime: Chime) {
        self.chime.get_or_insert((chime, 0));
    }
    /// Silence all voices, or hear them again. They are still taken in as they come, so that
    /// nothing old plays afterwards.
    pub fn deafen(&mut self, deaf: bool) {
        self.deaf = deaf;
    }
    /// Whether nothing waits to be played.
    #[cfg(test)]
    pub fn is_dry(&self) -> bool {
        self.voices.values().all(|v| v.waiting.is_empty())
    }
    /// The next sample to play, at `RATE`.
    pub fn next_sample(&mut self) -> f32 {
        let mut sum = 0.0;
        for voice in self.voices.values_mut() {
            if !voice.playing && !voice.waiting.is_empty() {
                voice.waited += 1;
            }
            voice.playing |= voice.waiting.len() >= START || voice.waited > PATIENCE;
            let next = if voice.playing {
                voice.waiting.pop_front()
            } else {
                None
            };
            voice.playing = next.is_some();
            let sample = match next.flatten() {
                Some(sample) => voice.conceal.real(sample),
                None => voice.conceal.fake(),
            };
            voice.applied += (voice.volume - voice.applied) * TURNING;
            let sample = sample * voice.applied;
            sum += match &mut voice.leaving {
                None => sample,
                Some(left) => {
                    *left = left.saturating_sub(1);
                    sample * *left as f32 / LEAVING as f32
                }
            };
        }
        let to = if self.deaf { 0.0 } else { 1.0 };
        self.hearing += (to - self.hearing).clamp(-TURNING, TURNING);
        sum *= self.hearing;
        if let Some((chime, at)) = &mut self.chime {
            match chime.sample(*at) {
                Some(sample) => {
                    sum += sample;
                    *at += 1;
                }
                None => self.chime = None,
            }
        }
        let sum = self.limiter.apply(sum);
        if self.played.len() == REMEMBERED {
            self.played.pop_front();
        }
        self.played.push_back(sum);
        sum
    }
    /// The oldest `samples` of what was played and not yet taken, about as many as the
    /// microphone has recorded meanwhile. Silence where nothing was.
    pub fn take_played(&mut self, samples: usize) -> Vec<f32> {
        // The speakers may have started long before the microphone.
        if !self.taken && !self.played.is_empty() {
            self.taken = true;
            self.played
                .drain(..self.played.len().saturating_sub(samples));
        }
        (0..samples.min(REMEMBERED))
            .map(|_| self.played.pop_front().unwrap_or(0.0))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(rate: u32, hertz: f32, samples: usize) -> Vec<f32> {
        let turn = std::f32::consts::TAU * hertz / rate as f32;
        (0..samples)
            .map(|i| (turn * i as f32).sin() * 0.5)
            .collect()
    }
    /// Loudness of `hertz` in a signal, and the loudness of all of it.
    fn heard(signal: &[f32], rate: u32, hertz: f32) -> (f32, f32) {
        let turn = std::f32::consts::TAU * hertz / rate as f32;
        let (mut a, mut b) = (0.0, 0.0);
        for (i, s) in signal.iter().enumerate() {
            a += s * (turn * i as f32).sin();
            b += s * (turn * i as f32).cos();
        }
        let n = signal.len() as f32;
        let all = signal.iter().map(|s| s * s).sum::<f32>() / n;
        ((a * a + b * b).sqrt() * 2.0 / n, (2.0 * all).sqrt())
    }
    fn frames(signal: &[f32], rate: u32) -> Vec<[i16; FRAME]> {
        let (mut cutter, mut out) = (Cutter::new(rate), vec![]);
        for s in signal {
            cutter.push(*s, |f| out.push(f));
        }
        out
    }

    #[test]
    fn any_rate_becomes_frames_of_the_same_tone() {
        for rate in [8000, 16_000, 24_000, 44_100, 48_000, 96_000, 192_000] {
            let out = frames(&tone(rate, 440.0, rate as usize), rate);
            assert!((49..=50).contains(&out.len()), "{rate}: {}", out.len());
            let flat: Vec<f32> = out
                .concat()
                .iter()
                .map(|s| f32::from(*s) / 32768.0)
                .collect();
            let (it, all) = heard(&flat, RATE, 440.0);
            assert!(it > 0.48 && all < 0.51, "{rate}: {it} of {all}");
        }
    }

    #[test]
    fn tones_too_high_for_the_wire_get_quiet() {
        let out = frames(&tone(48_000, 23_000.0, 48_000), 48_000).concat();
        let flat: Vec<f32> = out.iter().map(|s| f32::from(*s) / 32768.0).collect();
        assert!(heard(&flat, RATE, 1000.0).1 < 0.05);
    }

    #[test]
    fn packing_keeps_the_sound_and_every_frame_stands_alone() {
        let all = frames(&tone(RATE, 440.0, 50 * FRAME), RATE);
        let mut packer = Packer::default();
        let packed: Vec<_> = all.iter().map(|f| packer.pack(f)).collect();
        // The first frame has to find its step.
        for (frame, data) in all.iter().zip(&packed).skip(1).step_by(7) {
            let back = unpack(data).unwrap();
            let wrong: f64 = (frame.iter().zip(back))
                .map(|(a, b)| (f64::from(*a) - f64::from(b)).powi(2))
                .sum();
            let sound: f64 = frame.iter().map(|a| f64::from(*a).powi(2)).sum();
            assert!(sound / wrong > 300.0, "25 dB, not {}", sound / wrong);
        }
    }

    #[test]
    fn anything_can_be_unpacked_or_refused() {
        assert!(unpack(&[]).is_none() && unpack(&[0; PACKED + 1]).is_none());
        for byte in 0..=255 {
            assert_eq!(unpack(&[byte; PACKED]).is_some(), byte <= 88);
            let mut data = [byte; PACKED];
            data[2] = 88;
            assert!(unpack(&data).is_some());
        }
    }

    #[test]
    fn loud_noise_packs_without_running_over() {
        let mut packer = Packer::default();
        let square = std::array::from_fn(|i| if i / 7 % 2 == 0 { i16::MIN } else { i16::MAX });
        for _ in 0..10 {
            assert!(unpack(&packer.pack(&square)).is_some());
        }
    }

    #[test]
    fn voices_add_up_and_a_missing_frame_is_bridged() {
        let mut mixer = Mixer::default();
        for n in 0..3 {
            mixer.add("a", n, [8192; FRAME]);
            mixer.add("b", n, [4096; FRAME]);
        }
        // The voices fade in.
        for _ in 0..FRAME / 2 {
            mixer.next_sample();
        }
        for _ in FRAME / 2..2 * FRAME {
            assert_eq!(mixer.next_sample(), 0.375);
        }
        // Number 3 of "a" never came.
        mixer.remove(&"b");
        mixer.add("a", 4, [8192; FRAME]);
        let rest: Vec<f32> = (0..3 * FRAME).map(|_| mixer.next_sample()).collect();
        // The lost frame goes on at full volume for 10 ms, then fades.
        assert_eq!(rest[FRAME + FRAME / 4], 0.25);
        let end = rest[2 * FRAME - 1];
        assert!((0.15..0.25).contains(&end), "{end}");
        assert_eq!(rest[2 * FRAME + FRAME / 2], 0.25);
    }

    #[test]
    fn a_voice_that_stops_fades_and_starts_again() {
        let mut mixer = Mixer::default();
        mixer.add(1, 0, [16384; FRAME]);
        assert_eq!(mixer.next_sample(), 0.0, "one frame is too few to start");
        mixer.add(1, 1, [16384; FRAME]);
        let all: Vec<f32> = (0..3 * FRAME).map(|_| mixer.next_sample()).collect();
        assert_eq!((all[FRAME], all[2 * FRAME - 1]), (0.5, 0.5));
        assert!(all[0] < 0.03 && all.windows(2).all(|w| (w[0] - w[1]).abs() < 0.025));
        // 60 ms after the end there is silence.
        let tail: Vec<f32> = (0..3 * FRAME).map(|_| mixer.next_sample()).collect();
        assert_eq!(tail[2 * FRAME..], [0.0; FRAME]);
        for n in 50..52 {
            mixer.add(1, n, [16384; FRAME]);
        }
        assert!(mixer.next_sample() < 0.03, "it fades in again");
    }

    #[test]
    fn a_single_frame_is_played_after_a_while() {
        let mut mixer = Mixer::default();
        mixer.add(1, 0, [16384; FRAME]);
        let all: Vec<f32> = (0..6 * FRAME).map(|_| mixer.next_sample()).collect();
        let first = all.iter().position(|s| *s > 0.4).unwrap();
        // Fading in takes a few milliseconds more.
        assert!((PATIENCE..PATIENCE + FRAME / 4).contains(&first), "{first}");
        assert!(mixer.is_dry());
    }

    #[test]
    fn what_was_played_can_be_taken_and_is_bounded() {
        let mut mixer = Mixer::default();
        mixer.add(1, 0, [16384; FRAME]);
        mixer.add(1, 1, [16384; FRAME]);
        for _ in 0..100 * FRAME {
            mixer.next_sample();
        }
        assert_eq!(mixer.played.len(), REMEMBERED);
        mixer.add(1, 2, [16384; FRAME]);
        mixer.add(1, 3, [16384; FRAME]);
        for _ in 0..FRAME {
            mixer.next_sample();
        }
        assert_eq!(mixer.take_played(FRAME)[FRAME / 2..], [0.5; FRAME / 2]);
        assert_eq!(mixer.take_played(FRAME), [0.0; FRAME]);
    }

    #[test]
    fn a_chime_is_short_quiet_and_known_to_the_echo_canceller() {
        for chime in [Chime::Joined, Chime::Left, Chime::Message] {
            let mut mixer = Mixer::<u8>::default();
            mixer.ring(chime);
            // A second one while it sounds does not queue up.
            mixer.ring(chime);
            let mut played = vec![];
            for _ in 0..10 {
                let now: Vec<f32> = (0..FRAME).map(|_| mixer.next_sample()).collect();
                assert_eq!(mixer.take_played(FRAME), now);
                played.extend(now);
            }
            let long = chime.notes().len() * NOTE;
            let loudest = played.iter().fold(0.0f32, |a, s| a.max(s.abs()));
            assert!((0.05..=CHIME_LOUD).contains(&loudest), "{loudest}");
            assert!(played[long..].iter().all(|s| *s == 0.0), "{chime:?}");
            assert!(played.windows(2).all(|w| (w[0] - w[1]).abs() < 0.025));
            assert!((0..FRAME).all(|_| mixer.next_sample() == 0.0));
        }
    }

    #[test]
    fn a_deafened_mixer_plays_no_voice_and_keeps_none_for_later() {
        let mut mixer = Mixer::default();
        mixer.deafen(true);
        // What was on the way fades out in 10 ms.
        for _ in 0..FRAME {
            mixer.next_sample();
        }
        for n in 0..20 {
            mixer.add(1, n, [16384; FRAME]);
            let played: Vec<f32> = (0..FRAME).map(|_| mixer.next_sample()).collect();
            assert_eq!(played, [0.0; FRAME], "{n}");
        }
        assert!(mixer.voices[&1].waiting.len() <= START);
        mixer.deafen(false);
        mixer.add(1, 20, [16384; FRAME]);
        let played: Vec<f32> = (0..FRAME).map(|_| mixer.next_sample()).collect();
        assert_eq!(played[FRAME - 1], 0.5);
        assert!(played.windows(2).all(|w| (w[0] - w[1]).abs() < 0.025));
    }

    #[test]
    fn three_loud_voices_do_not_clip() {
        let mut mixer = Mixer::default();
        for n in 0..3 {
            for who in 0..3 {
                mixer.add(who, n, [24_000; FRAME]);
            }
        }
        let all: Vec<f32> = (0..3 * FRAME).map(|_| mixer.next_sample()).collect();
        assert!(all.iter().all(|s| s.abs() <= 0.901), "clipped");
        assert!(all[2 * FRAME] > 0.89, "{}", all[2 * FRAME]);
        // The echo canceller gets what the speakers got.
        assert_eq!(mixer.take_played(3 * FRAME), all);
    }

    #[test]
    fn a_fast_sound_card_does_not_add_delay_for_ever() {
        let mut mixer = Mixer::default();
        for n in 0..1000 {
            mixer.add(1, n, [0; FRAME]);
        }
        assert!(mixer.voices[&1].waiting.len() <= MOST);
    }

    /// Half an hour of somebody who never stops, on a sound card 100 parts per million off,
    /// with frames up to 10 ms late. Returns how often it ran dry, how often sound was cut
    /// out, the samples missing or cut in all, and the longest that waited.
    fn hours_apart(drift: f64, minutes: usize) -> (u32, u32, usize, usize) {
        let mut mixer = Mixer::default();
        let (mut dry, mut cuts, mut lost, mut longest) = (0, 0, 0, 0);
        let (mut frame, mut due, mut seed) = (0u32, 0.0_f64, 1u32);
        let mut was_dry = false;
        for now in 0..minutes * 60 * RATE as usize {
            if now as f64 >= due {
                let before = mixer.voices.get(&1).map_or(0, |v| v.waiting.len());
                mixer.add(1, frame, [1000; FRAME]);
                let after = mixer.voices[&1].waiting.len();
                if after < before {
                    cuts += 1;
                    lost += before + FRAME - after;
                }
                longest = longest.max(after);
                frame += 1;
                seed = seed.wrapping_mul(48_271) % 0x7fff_ffff;
                let late = f64::from(seed % (FRAME as u32 / 2));
                due = f64::from(frame) * FRAME as f64 * (1.0 + drift * 1e-6) + late;
            }
            mixer.next_sample();
            let empty = mixer.voices[&1].waiting.is_empty() && !mixer.voices[&1].playing;
            // The wait before the first start does not count.
            if empty && now > RATE as usize {
                dry += u32::from(!was_dry);
                lost += 1;
            }
            was_dry = empty;
        }
        (dry, cuts, lost, longest)
    }

    /// `cargo test --release -p velark-voice clocks_apart -- --ignored --nocapture`
    #[test]
    #[ignore = "prints the numbers"]
    fn clocks_apart_report() {
        for drift in [-100.0, 0.0, 100.0] {
            let (dry, cuts, lost, longest) = hours_apart(drift, 30);
            println!(
                "{drift:+4} ppm, 30 min: ran dry {dry}, cut {cuts}, {} ms missing or cut, \
                 at most {} ms waiting",
                lost * 1000 / RATE as usize,
                longest * 1000 / RATE as usize
            );
            assert!(cuts <= 3 && longest <= MOST && lost < RATE as usize / 4);
        }
    }

    #[test]
    fn a_voice_that_is_removed_fades_and_is_forgotten() {
        let mut mixer = Mixer::default();
        mixer.add(1, 0, [8192; FRAME]);
        mixer.add(1, 1, [8192; FRAME]);
        for _ in 0..FRAME / 2 {
            mixer.next_sample();
        }
        mixer.remove(&1);
        let tail: Vec<f32> = (0..3 * FRAME).map(|_| mixer.next_sample()).collect();
        assert!((tail[0] - 0.25).abs() < 0.01, "{}", tail[0]);
        assert!(tail.windows(2).all(|w| (w[0] - w[1]).abs() < 0.02));
        assert_eq!(
            tail[LEAVING as usize..],
            [0.0; 3 * FRAME - LEAVING as usize]
        );
        mixer.remove(&2);
        assert!(mixer.voices.is_empty());
    }

    #[test]
    fn leaving_sound_out_does_not_click() {
        let mut mixer = Mixer::default();
        mixer.add(1, 0, [8192; FRAME]);
        mixer.add(1, 1, [8192; FRAME]);
        let mut all: Vec<f32> = (0..FRAME).map(|_| mixer.next_sample()).collect();
        // Far too much at once, so that most of it is left out.
        for n in 2..8 {
            mixer.add(1, n, [-8192; FRAME]);
        }
        all.extend((0..FRAME).map(|_| mixer.next_sample()));
        let jumps = all[FRAME / 2..].windows(2).map(|w| (w[1] - w[0]).abs());
        let most = jumps.fold(0.0, f32::max);
        assert!((0.001..0.03).contains(&most), "{most}");
        assert_eq!(all[2 * FRAME - 1], -0.25);
    }

    /// `cargo test --release -p velark-voice callback_time -- --ignored --nocapture`
    #[test]
    #[ignore = "prints the numbers"]
    fn callback_time_report() {
        for voices in [1, 3, 8] {
            let mut mixer = Mixer::default();
            let mut times: Vec<_> = (0..500)
                .map(|n| {
                    // Every other time all of them run out at once, the worst there is.
                    for who in 0..voices {
                        let wave = std::array::from_fn(|i| ((i % 160) as i16 - 80) * 100);
                        mixer.add(who, n, wave);
                        mixer.add(who, n + 1, wave);
                    }
                    let start = std::time::Instant::now();
                    for _ in 0..3 * FRAME {
                        std::hint::black_box(mixer.next_sample());
                    }
                    let took = start.elapsed() / 3;
                    mixer.clear();
                    took
                })
                .collect();
            times.sort();
            println!(
                "{voices} voices, per 20 ms: median {:?}, 99 % {:?}",
                times[250], times[495]
            );
        }
    }

    #[test]
    fn who_leaves_is_forgotten_without_speakers_too() {
        let mut mixer = Mixer::default();
        for who in 0..100 {
            mixer.add(who, 0, [1000; FRAME]);
            mixer.remove(&who);
        }
        assert!(mixer.voices.len() <= 1, "{} voices", mixer.voices.len());
    }

    #[test]
    fn a_voice_is_played_as_loud_as_the_listener_wants() {
        let loudness = |volume: Option<f32>| {
            let mut mixer = Mixer::default();
            for number in 0..8 {
                mixer.add("ann", number, [4000; FRAME]);
                if let Some(volume) = volume {
                    mixer.set_volume(&"ann", volume);
                }
                for _ in 0..FRAME {
                    mixer.next_sample();
                }
            }
            mixer.next_sample().abs()
        };
        let usual = loudness(None);
        assert!(usual > 0.1);
        assert!(loudness(Some(0.0)) < 0.001);
        assert!((loudness(Some(0.5)) / usual - 0.5).abs() < 0.02);
        assert!((loudness(Some(2.0)) / usual - 2.0).abs() < 0.05);
        // Nonsense does no harm.
        assert!(loudness(Some(f32::NAN)) > 0.1 && loudness(Some(1e9)) < 1.0);
    }
}
