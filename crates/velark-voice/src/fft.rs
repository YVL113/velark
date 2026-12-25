//! A Fourier transform of one size, for real signals. The size is two blocks of 10 ms, so
//! that the echo canceller and the noise suppressor share it.
use std::ops::{Add, AddAssign, Mul, Sub};

/// 10 ms at 24 kHz.
pub const BLOCK: usize = 240;
/// Points of the transform.
pub const SIZE: usize = 2 * BLOCK;
/// Different bins of a real signal.
pub const BINS: usize = BLOCK + 1;

#[derive(Clone, Copy, Default)]
pub struct C {
    pub re: f32,
    pub im: f32,
}
impl C {
    pub fn power(self) -> f32 {
        self.re * self.re + self.im * self.im
    }
    pub fn conj(self) -> C {
        C {
            re: self.re,
            im: -self.im,
        }
    }
    pub fn scale(self, by: f32) -> C {
        C {
            re: self.re * by,
            im: self.im * by,
        }
    }
}
impl Add for C {
    type Output = C;
    fn add(self, o: C) -> C {
        C {
            re: self.re + o.re,
            im: self.im + o.im,
        }
    }
}
impl AddAssign for C {
    fn add_assign(&mut self, o: C) {
        *self = *self + o;
    }
}
impl Sub for C {
    type Output = C;
    fn sub(self, o: C) -> C {
        C {
            re: self.re - o.re,
            im: self.im - o.im,
        }
    }
}
impl Mul for C {
    type Output = C;
    fn mul(self, o: C) -> C {
        C {
            re: self.re * o.re - self.im * o.im,
            im: self.re * o.im + self.im * o.re,
        }
    }
}

pub type Spectrum = [C; BINS];
pub const SILENT: Spectrum = [C { re: 0.0, im: 0.0 }; BINS];

pub struct Fft {
    turns: [C; SIZE],
}
impl Default for Fft {
    fn default() -> Self {
        let turns = std::array::from_fn(|k| {
            let angle = -std::f32::consts::TAU * k as f32 / SIZE as f32;
            C {
                re: angle.cos(),
                im: angle.sin(),
            }
        });
        Self { turns }
    }
}
impl Fft {
    /// Mixed radix, since 480 is not a power of two.
    fn go(&self, input: &[C], stride: usize, out: &mut [C]) {
        let n = out.len();
        if n == 1 {
            out[0] = input[0];
            return;
        }
        let p = [2, 3, 5]
            .into_iter()
            .find(|p| n.is_multiple_of(*p))
            .unwrap_or(n);
        let m = n / p;
        for (r, part) in out.chunks_exact_mut(m).enumerate() {
            self.go(&input[r * stride..], stride * p, part);
        }
        let step = SIZE / n;
        for k in 0..m {
            let mut t = [C::default(); 5];
            for r in 0..p {
                t[r] = out[r * m + k] * self.turns[r * k * step];
            }
            for s in 0..p {
                let mut sum = t[0];
                for r in 1..p {
                    sum += t[r] * self.turns[r * s % p * (SIZE / p)];
                }
                out[s * m + k] = sum;
            }
        }
    }

    pub fn forward(&self, signal: &[f32; SIZE]) -> Spectrum {
        let input = signal.map(|re| C { re, im: 0.0 });
        let mut out = [C::default(); SIZE];
        self.go(&input, 1, &mut out);
        std::array::from_fn(|k| out[k])
    }

    pub fn inverse(&self, spectrum: &Spectrum) -> [f32; SIZE] {
        // The other half mirrors the first. Conjugating before and after turns it around.
        let input: [C; SIZE] = std::array::from_fn(|k| match k {
            k if k < BINS => spectrum[k].conj(),
            k => spectrum[SIZE - k],
        });
        let mut out = [C::default(); SIZE];
        self.go(&input, 1, &mut out);
        out.map(|c| c.re / SIZE as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_transform_and_back_gives_the_signal_and_matches_the_definition() {
        let fft = Fft::default();
        let signal = std::array::from_fn(|i| ((i * i % 97) as f32 / 97.0) - 0.4);
        let spectrum = fft.forward(&signal);
        for k in [0, 1, 7, 100, BLOCK] {
            let (mut re, mut im) = (0.0_f64, 0.0_f64);
            for (i, s) in signal.iter().enumerate() {
                let angle = -std::f64::consts::TAU * (k * i) as f64 / SIZE as f64;
                re += f64::from(*s) * angle.cos();
                im += f64::from(*s) * angle.sin();
            }
            assert!((f64::from(spectrum[k].re) - re).abs() < 1e-2, "{k}");
            assert!((f64::from(spectrum[k].im) - im).abs() < 1e-2, "{k}");
        }
        let back = fft.inverse(&spectrum);
        assert!(back.iter().zip(signal).all(|(a, b)| (a - b).abs() < 1e-4));
    }
}
