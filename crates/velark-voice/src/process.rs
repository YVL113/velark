//! Cleans what the microphone hears before it is sent, and holds back silence.
use crate::{
    echo::{Canceller, Path},
    fft::{BLOCK, Fft},
    level::Leveller,
    sound::FRAME,
    suppress::Suppressor,
};
use std::time::Duration;

/// Echo cancelling, noise suppression, voice detection and volume for one microphone.
pub struct Processor {
    fft: Fft,
    canceller: Canceller,
    suppressor: Suppressor,
    leveller: Leveller,
}
impl Default for Processor {
    fn default() -> Self {
        Self {
            fft: Fft::default(),
            canceller: Canceller::new(),
            suppressor: Suppressor::new(),
            leveller: Leveller::default(),
        }
    }
}
impl Processor {
    /// By how much the voice is turned up, in dB.
    #[cfg(test)]
    pub fn gain(&self) -> f32 {
        self.leveller.gain()
    }

    /// How many samples of what was played to hand to the next `process`. It is a frame,
    /// give or take the difference of the two clocks.
    pub fn wanted(&self) -> usize {
        self.canceller.wanted(FRAME)
    }

    /// `mic` is what the microphone heard and `far` what the speakers played since the
    /// last call, both at `RATE`. Returns the cleaned sound, 10 ms behind `mic`, and whether
    /// somebody talks in it.
    pub fn process(&mut self, mic: &[i16; FRAME], far: &[f32]) -> ([i16; FRAME], bool) {
        self.canceller.feed(far);
        let mut out = [0; FRAME];
        let mut speech = false;
        let blocks = out.as_chunks_mut::<BLOCK>().0.iter_mut();
        for (out, mic) in blocks.zip(mic.as_chunks::<BLOCK>().0) {
            let mic = mic.map(|s| f32::from(s) / 32768.0);
            let cancelled = self.canceller.process(&self.fft, &mic);
            let (mut clean, talks) = self.suppressor.process(&self.fft, &cancelled);
            // While the speakers may be heard, the loudness could be theirs.
            let ours = !cancelled.far || cancelled.path == Path::NoEcho;
            self.leveller.process(&mut clean, talks, ours);
            *out = clean.map(|s| (s.clamp(-1.0, 1.0) * 32767.0) as i16);
            speech |= talks;
        }
        (out, speech)
    }
}

/// Frames that are still sent after the last one with speech, 300 ms. Ends of words are soft.
const HANGOVER: u32 = 15;

/// Lets frames through while somebody talks, and the one before, so that no word starts cut.
///
/// One frame before costs no delay: the listener waits for two frames before playing, and
/// now both are there at once.
#[derive(Default)]
pub struct Gate {
    open: u32,
    held: Option<(Duration, [i16; FRAME])>,
}
impl Gate {
    pub fn push(
        &mut self,
        at: Duration,
        frame: [i16; FRAME],
        speech: bool,
        mut send: impl FnMut(Duration, &[i16; FRAME]),
    ) {
        if speech {
            if let Some((at, before)) = self.held.take() {
                send(at, &before);
            }
            self.open = HANGOVER + 1;
        }
        if self.open > 0 {
            self.open -= 1;
            send(at, &frame);
            self.held = None;
        } else {
            self.held = Some((at, frame));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_word_is_sent_with_the_frame_before_it_and_a_tail_after() {
        let mut gate = Gate::default();
        let mut sent = vec![];
        for n in 0..100u64 {
            let speech = (40..43).contains(&n);
            gate.push(
                Duration::from_millis(20 * n),
                [0; FRAME],
                speech,
                |at, _| {
                    sent.push(at.as_millis() / 20);
                },
            );
        }
        // One before, the word from 40 to 42, and 300 ms after.
        assert_eq!(sent, (39..58).collect::<Vec<_>>());
    }
}
