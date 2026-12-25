//! Packs voices with Opus, in frames of one size: how long a frame is would tell something of
//! what is said, also when it is encrypted.
use crate::sound::{FRAME, PACKED, RATE};
use opus_pure::{Application, OpusDecoder, OpusEncoder, RateControl};

/// Bytes of a frame in a small room, 64 kbit/s: nearer to the voice than `Packer` with a
/// third less.
pub const FINE: usize = 160;
/// And in a larger one, 40 kbit/s, since its host sends every voice to everybody.
pub const SMALL: usize = 100;
/// A room with more listeners is a larger one.
const FEW: usize = 4;
/// A frame of `Packer` is told apart by its length.
const _: () = assert!(FINE < PACKED && SMALL < PACKED);
const COMPLEXITY: i32 = 5;
/// Frames in a row that are bridged. After more the voice begins anew.
const BRIDGED: u32 = 3;

/// In a `Box`, as is `Ear`: it is tens of kilobytes, too much for the stack of a future.
pub struct Coder(Box<OpusEncoder>);
impl Coder {
    pub fn new() -> Option<Self> {
        // The modes for speech stay at half the volume for 100 ms after a lost frame. This one
        // is as good at these rates, and adds 2.5 ms of delay instead of 6.5.
        let mode = Application::RestrictedLowDelay;
        let mut encoder = OpusEncoder::new(RATE as i32, 1, mode).ok()?;
        encoder.rate_control = RateControl::Cbr;
        encoder.complexity = COMPLEXITY;
        Some(Self(Box::new(encoder)))
    }
    pub fn pack(&mut self, frame: &[i16; FRAME], listeners: usize) -> Option<Vec<u8>> {
        let size = if listeners > FEW { SMALL } else { FINE };
        self.0.bitrate_bps = (size * 8) as i32 * (RATE as i32 / FRAME as i32);
        let mut out = vec![0; size];
        let n = self.0.encode_s16(frame, FRAME, &mut out).ok()?;
        (n == size).then_some(out)
    }
}

/// Unpacks one voice.
pub struct Ear {
    decoder: Box<OpusDecoder>,
    /// Of the last frame.
    number: u32,
}
impl Ear {
    pub fn new(number: u32) -> Option<Self> {
        Some(Self {
            decoder: Box::new(OpusDecoder::new(RATE as i32, 1).ok()?),
            number: number.wrapping_sub(1),
        })
    }
    /// `None` if it is no frame. It comes from another person's computer.
    pub fn unpack(&mut self, number: u32, data: &[u8]) -> Option<[i16; FRAME]> {
        if data.is_empty() || data.len() > FINE {
            return None;
        }
        let mut out = [0; FRAME];
        let missing = number.wrapping_sub(self.number).wrapping_sub(1);
        if missing <= BRIDGED {
            // What is played there comes from the mixer. This only keeps the decoder in step.
            for _ in 0..missing {
                let _ = self.decoder.decode_s16(&[], FRAME, &mut out);
            }
        }
        self.number = number;
        let n = self.decoder.decode_s16(data, FRAME, &mut out).ok()?;
        (n == FRAME).then_some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(n: usize) -> [i16; FRAME] {
        let turn = std::f32::consts::TAU * 440.0 / RATE as f32;
        std::array::from_fn(|i| ((turn * (n * FRAME + i) as f32).sin() * 8000.0) as i16)
    }
    fn power(frame: &[i16]) -> f32 {
        let sum: f32 = frame.iter().map(|s| f32::from(*s).powi(2)).sum();
        (sum / frame.len() as f32).sqrt()
    }

    #[test]
    fn a_voice_comes_through_at_one_size_and_recovers_at_once_after_a_gap() {
        for (listeners, size) in [(1, FINE), (4, FINE), (5, SMALL)] {
            let (mut coder, mut ear) = (Coder::new().unwrap(), Ear::new(0).unwrap());
            for n in 0..200 {
                // Silence takes as many bytes as speech.
                let frame = if n % 50 < 40 { tone(n) } else { [0; FRAME] };
                let packed = coder.pack(&frame, listeners).unwrap();
                assert_eq!(packed.len(), size);
                // A word that loses one of its first frames is quiet for longer.
                if n % 7 == 3 && n % 50 > 4 || (110..130).contains(&n) {
                    continue;
                }
                let heard = ear.unpack(n as u32, &packed).unwrap();
                if (1..40).contains(&(n % 50)) {
                    let part = power(&heard) / power(&frame);
                    assert!((0.8..1.2).contains(&part), "frame {n}: {part}");
                }
            }
        }
    }

    #[test]
    fn bytes_of_strangers_do_no_harm() {
        let mut state = 1_u64;
        let mut dice = move || {
            state = state.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
            (state >> 33) as u32
        };
        let (mut coder, mut ear) = (Coder::new().unwrap(), Ear::new(0).unwrap());
        for n in 0..3000 {
            let mut data = coder.pack(&tone(n), 1).unwrap();
            for _ in 0..dice() % 4 {
                data[dice() as usize % FINE] = dice() as u8;
            }
            if n % 3 == 0 {
                data.fill_with(|| dice() as u8);
            }
            let _ = ear.unpack(dice() % 5 + n as u32, &data);
            let _ = ear.unpack(n as u32, &data[..dice() as usize % FINE]);
        }
        assert!(ear.unpack(0, &[]).is_none() && ear.unpack(0, &[0; FINE + 1]).is_none());
    }
}
